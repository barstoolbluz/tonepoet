//! Advanced Analysis orchestration, independent of Basic and of any screen.
//! The decoder, cache, source grouping and SoX conversion belong to TonePoet;
//! all measurement arithmetic and album reductions belong to audioscopy.

mod cache;
mod decode;
mod programme;
mod resample;
mod worker;

pub use audioscopy::{
    comparison::{Measurement as ComparisonMeasurement, Measurements as ComparisonMeasurements,
        ReferenceSource, SameAudioPolicy},
    Band, Encoding, Format, Measurement, Measurements, NoiseView, Outcome, Settings, Value,
    Weighting,
};
use audioscopy::comparison as cmp;
use std::path::{Path, PathBuf};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// A physical recording or an explicitly selected album scope. CUE offsets
/// refer to the decoded carrier, never to temporary extracted audio tracks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input {
    File(PathBuf),
    AlbumDirectory(PathBuf),
    AlbumFiles(Vec<PathBuf>),
    Cue(PathBuf),
}

/// The reference timebase is an assertion by the caller, not an inference
/// from the codec, extension or measured spectrum.
#[derive(Clone, Debug)]
pub struct Reference {
    pub input: Input,
    pub source: ReferenceSource,
}

/// One immutable job. No analysis or filesystem access occurs on construction.
#[derive(Clone, Debug)]
pub struct Request {
    pub input: Input,
    pub measurements: Measurements,
    pub settings: Settings,
    pub noise_view: NoiseView,
    pub reference: Option<Reference>,
    pub comparisons: ComparisonMeasurements,
    /// Required when SameAudio is selected with a reference. No implicit cutoff.
    pub same_audio_policy: Option<SameAudioPolicy>,
}
impl Request {
    /// Inventory defaults; effective bits stays opt-in until a UI decision.
    pub fn new(input: Input) -> Self {
        use Measurement as M;
        Self {
            input,
            measurements: Measurements::new(&[
                M::LoudnessRange, M::BitsInUse, M::Bandwidth, M::NoiseFloor,
                M::DynamicRange, M::Correlation, M::Balance,
            ]),
            settings: Settings::default(),
            noise_view: NoiseView::default(),
            reference: None,
            comparisons: ComparisonMeasurements::new(&[ComparisonMeasurement::NullDepth]),
            same_audio_policy: None,
        }
    }
}

/// Explicit resource policies for the private cache. The default supports long
/// high-rate programmes without allocating their complete PCM on the heap.
#[derive(Clone, Debug)]
pub struct Options {
    pub max_source_bytes: u64,
    pub max_cache_bytes: u64,
    pub sox_program: PathBuf,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            max_source_bytes: 64 * 1024 * 1024 * 1024,
            max_cache_bytes: 256 * 1024 * 1024 * 1024,
            sox_program: PathBuf::from("sox"),
        }
    }
}

/// A logical programme track, including the original physical extent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackIdentity {
    pub path: PathBuf,
    pub disc_number: u32,
    pub track_number: Option<u32>,
    pub start_frame: u64,
    pub frames: u64,
    pub format: Format,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub measurement: Measurement,
    pub outcome: Outcome<Value>,
}

/// Comparison values keep their original typed shape and units.
#[derive(Clone, Debug, PartialEq)]
pub enum ComparisonValue {
    Scalar(f64),
    TonalBalance(cmp::TonalBalance),
    Speed(cmp::Speed),
    PolarityAndChannels(cmp::PolarityAndChannels),
    SameAudio(cmp::SameAudio),
    SameAudioCount(cmp::SameAudioCount),
    ResidualOverTime(cmp::ResidualSummary),
}

#[derive(Clone, Debug, PartialEq)]
pub struct ComparisonRow {
    pub measurement: ComparisonMeasurement,
    pub outcome: Outcome<ComparisonValue>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TrackResult {
    pub identity: TrackIdentity,
    pub rows: Vec<Row>,
    pub against_reference: Vec<ComparisonRow>,
    /// Actual comparison support at the common rate, when attempted.
    pub alignment: Option<Outcome<cmp::AlignmentSupport>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProgrammeResult {
    pub tracks: Vec<TrackResult>,
    /// None for a file selection, Some (possibly empty) for an album.
    pub album_rows: Option<Vec<Row>>,
    pub album_against_reference: Option<Vec<ComparisonRow>>,
}

/// Work counters are real operations, not estimates from a cache-hit flag.
/// They allow host tests to distinguish a new measurement from a new decode.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Diagnostics {
    pub decodes: u64,
    pub track_passes: u64,
    pub measured_rows: u64,
    pub comparison_passes: u64,
    pub compared_rows: u64,
    pub resamples: u64,
    pub album_range_passes: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AnalysisResult {
    pub programme: ProgrammeResult,
    pub reference: Option<ProgrammeResult>,
    pub diagnostics: Diagnostics,
}

/// Latest work stage. Per-file decode and PCM analysis report actual frame
/// counts; total may be unknown for a decoder that does not declare a length.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Progress {
    Queued,
    WaitingForCache,
    Resolving,
    Decoding { path: PathBuf, frames: u64 },
    Measuring { path: PathBuf, frames: u64, total: u64 },
    Resampling { path: PathBuf, target_rate: u32 },
    Comparing { completed: usize, total: usize },
    AlbumRange { completed: usize, total: usize },
    Finished,
    Cancelled,
    Failed,
}

/// A handle that can be polled by a future UI without blocking its event loop.
pub struct Job {
    cancel: CancellationToken,
    progress: watch::Receiver<Progress>,
    join: Option<tokio::task::JoinHandle<anyhow::Result<AnalysisResult>>>,
}
impl Job {
    pub fn progress(&self) -> watch::Receiver<Progress> {
        self.progress.clone()
    }
    pub fn cancel(&self) {
        self.cancel.cancel();
    }
    pub async fn finish(mut self) -> anyhow::Result<AnalysisResult> {
        // Await by reference so dropping an awaiting caller still cancels via
        // Drop. Taking the handle before await would detach the worker.
        let result = self.join.as_mut().expect("job can be finished only once").await;
        self.join.take();
        result?
    }
}
impl Drop for Job {
    fn drop(&mut self) {
        if self.join.is_some() {
            self.cancel.cancel();
        }
    }
}

/// Service configuration. The application cache is separate from Basic's DB.
/// Instantiate with `new` in the application; explicit storage is for tests
/// and applications that have already established a private storage root.
#[derive(Clone, Debug)]
pub struct AdvancedAnalysis {
    root: PathBuf,
    options: Options,
}
impl AdvancedAnalysis {
    pub fn new() -> anyhow::Result<Self> {
        let root = dirs::cache_dir()
            .ok_or_else(|| anyhow::anyhow!("no application cache directory available"))?
            .join("tonepoet")
            .join("advanced-analysis-v1");
        Ok(Self::with_storage(root, Options::default()))
    }

    pub fn with_storage(root: PathBuf, options: Options) -> Self {
        Self { root, options }
    }

    pub fn storage_path(&self) -> &Path {
        &self.root
    }

    /// Start a job from an active Tokio runtime. All file and DSP work occurs
    /// in the blocking pool. A dropped or explicitly cancelled job is stopped
    /// cooperatively; only complete cache records can become visible.
    pub fn start(&self, request: Request) -> anyhow::Result<Job> {
        let runtime = tokio::runtime::Handle::try_current()?;
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let (sender, progress) = watch::channel(Progress::Queued);
        let service = self.clone();
        let join = runtime.spawn_blocking(move || {
            let result = worker::run(service, request, &token, &sender);
            sender.send_replace(if token.is_cancelled() {
                Progress::Cancelled
            } else if result.is_ok() {
                Progress::Finished
            } else {
                Progress::Failed
            });
            result
        });
        Ok(Job { cancel, progress, join: Some(join) })
    }
}

fn check(cancel: &CancellationToken) -> anyhow::Result<()> {
    if cancel.is_cancelled() {
        return Err(audioscopy::Error::Cancelled.into());
    }
    Ok(())
}

fn lift<T>(outcome: Outcome<T>, f: impl FnOnce(T) -> ComparisonValue) -> Outcome<ComparisonValue> {
    match outcome {
        Outcome::Value(value) => Outcome::Value(f(value)),
        Outcome::CantTell(reason) => Outcome::CantTell(reason),
        Outcome::NotApplicable => Outcome::NotApplicable,
        Outcome::NotRequested => Outcome::NotRequested,
    }
}

fn track_comparison_rows(report: &cmp::TrackComparison, selection: ComparisonMeasurements) -> Vec<ComparisonRow> {
    use ComparisonMeasurement as M;
    use ComparisonValue as V;
    M::ALL.into_iter().filter(|m| selection.contains(*m)).map(|measurement| {
        let outcome = match measurement {
            M::NullDepth => lift(report.null_depth_db.clone(), V::Scalar),
            M::TonalBalance => lift(report.tonal_balance.clone(), V::TonalBalance),
            M::Speed => lift(report.speed.clone(), V::Speed),
            M::PolarityAndChannels => lift(report.polarity_and_channels.clone(), V::PolarityAndChannels),
            M::SameAudio => lift(report.same_audio.clone(), V::SameAudio),
            M::TrackLevels => lift(report.track_levels_db.clone(), V::Scalar),
            M::TimingDrift => lift(report.timing_drift_percent.clone(), V::Scalar),
            M::ResidualOverTime => lift(report.residual_over_time.clone(), V::ResidualOverTime),
        };
        ComparisonRow { measurement, outcome }
    }).collect()
}

fn album_comparison_rows(report: cmp::AlbumComparison, selection: ComparisonMeasurements) -> Vec<ComparisonRow> {
    use ComparisonMeasurement as M;
    use ComparisonValue as V;
    M::ALL.into_iter().filter(|m| selection.contains(*m)).map(|measurement| {
        let outcome = match measurement {
            M::NullDepth => lift(report.null_depth_db.clone(), V::Scalar),
            M::TonalBalance => lift(report.tonal_balance.clone(), V::TonalBalance),
            M::Speed => lift(report.speed.clone(), V::Speed),
            M::PolarityAndChannels => lift(report.polarity_and_channels.clone(), V::PolarityAndChannels),
            M::SameAudio => lift(report.same_audio.clone(), V::SameAudioCount),
            M::TrackLevels => lift(report.track_levels_db.clone(), V::Scalar),
            M::TimingDrift => lift(report.timing_drift_percent.clone(), V::Scalar),
            M::ResidualOverTime => lift(report.residual_over_time.clone(), V::ResidualOverTime),
        };
        ComparisonRow { measurement, outcome }
    }).collect()
}

fn unavailable_comparison(selection: ComparisonMeasurements, reason: Option<&str>) -> Vec<ComparisonRow> {
    ComparisonMeasurement::ALL.into_iter().filter(|m| selection.contains(*m)).map(|measurement| {
        ComparisonRow {
            measurement,
            outcome: reason.map_or(Outcome::NotApplicable, |r| Outcome::CantTell(r.to_owned())),
        }
    }).collect()
}
