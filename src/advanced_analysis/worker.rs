//! Cache orchestration. A job owns the store lock and never publishes a
//! partially computed measurement. The UI receives only completed reports.
use super::{cache::{self, PcmMap, PcmMeta, Stamp, Store}, decode, programme, resample::Converter, *};
use anyhow::{bail, Context, Result};
use audioscopy::{Analyzer, ContinuousRange, Track};
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Clone)]
struct Span { id: String, key: String, meta: PcmMeta, start: u64, frames: u64 }
impl Span {
    fn samples<'a>(&self, map: &'a PcmMap) -> Result<&'a [f64]> {
        let channels = self.meta.format.channels;
        let start = usize::try_from(self.start)?.checked_mul(channels).context("PCM start overflow")?;
        let n = usize::try_from(self.frames)?.checked_mul(channels).context("PCM length overflow")?;
        map.samples().get(start..start.checked_add(n).context("PCM span overflow")?).context("track exceeds PCM extent")
    }
    fn chunks(&self) -> usize { (65536 / self.meta.format.channels).max(1) * self.meta.format.channels }
}
struct Logical { identity: TrackIdentity, span: Span, records: Vec<Track> }
struct Measured { tracks: Vec<Logical>, result: ProgrammeResult }
struct Worker<'a> {
    store: Store,
    cancel: &'a CancellationToken,
    progress: &'a watch::Sender<Progress>,
    diagnostics: Diagnostics,
    physical: HashMap<PathBuf, (Stamp, String, PcmMeta)>,
    verified: HashSet<String>,
    converter: Option<Converter>,
}

pub(super) fn run(service: AdvancedAnalysis, request: Request, cancel: &CancellationToken,
    progress: &watch::Sender<Progress>) -> Result<AnalysisResult> {
    if !(-200.0..=0.0).contains(&request.settings.quiet_threshold_dbfs)
        || !(0.05..=60.0).contains(&request.settings.shortest_gap_seconds) { bail!("invalid advanced analysis quiet settings"); }
    if request.reference.is_some() && request.comparisons.contains(ComparisonMeasurement::SameAudio)
        && request.same_audio_policy.is_none() { bail!("Same Audio requires an explicit null-depth and unity-gain policy"); }
    progress.send_replace(Progress::Resolving);
    let subject = programme::resolve(&request.input, cancel)?;
    let reference = request.reference.as_ref().map(|r| programme::resolve(&r.input, cancel)).transpose()?;
    let mut programmes = vec![&subject];
    if let Some(r) = &reference { programmes.push(r); }
    let root = programme::private_root(&service.root, &programmes)?;
    let store = Store::open(&root, service.options, cancel, progress)?;
    let mut worker = Worker { store, cancel, progress, diagnostics: Diagnostics::default(), physical: HashMap::new(), verified: HashSet::new(), converter: None };
    // Capture identities before decoding any sources. Verify them again before
    // returning a result, including a completely warm request.
    let mut stamps = HashMap::new();
    for p in &programmes {
        for t in &p.tracks {
            if !stamps.contains_key(&t.path) { stamps.insert(t.path.clone(), Stamp::capture(&t.path, cancel)?); }
        }
    }
    let mut measured = worker.measure(&subject, &request, &stamps)?;
    let reference_result = if let (Some(r), Some(spec)) = (&reference, &request.reference) {
        let reference = worker.measure(r, &request, &stamps)?;
        if request.comparisons.bits() != 0 { worker.compare(&mut measured, &reference, spec.source, request.comparisons, request.same_audio_policy)?; }
        Some(reference.result)
    } else { None };
    for (path, stamp) in stamps { stamp.verify(&path, cancel)?; }
    for p in programmes { for (path, stamp) in &p.cues { stamp.verify(path, cancel)?; } }
    check(cancel)?;
    Ok(AnalysisResult { programme: measured.result, reference: reference_result, diagnostics: worker.diagnostics })
}

fn unsupported_loudness(format: &Format, m: Measurement) -> bool {
    format.channels > 2 && format.loudness_roles.is_none() && matches!(m,
        Measurement::LoudnessRange | Measurement::ShortTermMaximum | Measurement::LoudnessOverTime)
}
const ROLE_REASON: &str = "multichannel loudness requires authoritative channel roles";

impl Worker<'_> {
    fn physical(&mut self, path: &Path, stamp: &Stamp) -> Result<(String, PcmMeta)> {
        if let Some((_, id, meta)) = self.physical.get(path) { return Ok((id.clone(), meta.clone())); }
        stamp.verify(path, self.cancel)?;
        let id = decode::source_id(stamp)?;
        let meta = match self.store.pcm_meta(&id)? {
            Some(meta) => meta,
            None => {
                let meta = decode::decode(path, stamp, &mut self.store, &id, self.cancel, self.progress)?;
                self.diagnostics.decodes += 1;
                self.verified.insert(id.clone());
                meta
            }
        };
        self.physical.insert(path.to_owned(), (stamp.clone(), id.clone(), meta.clone()));
        Ok((id, meta))
    }
    fn map(&mut self, span: &Span) -> Result<PcmMap> {
        check(self.cancel)?;
        let path = self.store.pcm(&span.id);
        if !self.verified.contains(&span.id) {
            if cache::digest_file(&path, self.cancel)? != span.meta.digest {
                // Invalidate just the PCM manifest; completed statistics stay
                // bound to their original digest. The next job re-decodes.
                let manifest = self.store.path("source", &span.id);
                std::fs::remove_file(manifest)?;
                bail!("cached PCM checksum mismatch; retry to reconstruct private cache");
            }
            self.verified.insert(span.id.clone());
        }
        PcmMap::open(&path, &span.meta)
    }
    fn logical(&mut self, spec: &programme::TrackSpec, stamp: &Stamp) -> Result<Logical> {
        let (id, meta) = self.physical(&spec.path, stamp)?;
        let frame = |cue: u32| u64::from(cue) * u64::from(meta.format.sample_rate) / 75;
        let start = frame(spec.start);
        let end = spec.end.map_or(meta.frames, frame);
        if start >= end || end > meta.frames { bail!("CUE track exceeds decoded carrier extent: {}", spec.path.display()); }
        let frames = end - start;
        let key = cache::key("logical-span", &(&id, start, frames, meta.digest))?;
        let identity = TrackIdentity { path: spec.path.clone(), disc_number: spec.disc, track_number: spec.number, start_frame: start, frames, format: meta.format.clone() };
        Ok(Logical { identity, span: Span { id, key, meta, start, frames }, records: Vec::new() })
    }
    fn measure(&mut self, programme: &programme::Programme, request: &Request, stamps: &HashMap<PathBuf, Stamp>) -> Result<Measured> {
        let mut tracks = Vec::with_capacity(programme.tracks.len());
        let mut results = Vec::with_capacity(programme.tracks.len());
        for spec in &programme.tracks {
            check(self.cancel)?;
            let mut track = self.logical(spec, &stamps[&spec.path])?;
            self.track(&mut track, request)?;
            let rows = Measurement::ALL.into_iter().filter(|m| request.measurements.contains(*m)).map(|measurement| -> Result<Row> {
                let outcome = if unsupported_loudness(&track.identity.format, measurement) { Outcome::CantTell(ROLE_REASON.to_owned()) }
                    else { track.records.iter().find(|r| r.selection().contains(measurement))
                        .context("selected track row missing from cache")?.measure(measurement, request.noise_view) };
                if matches!(outcome, Outcome::NotRequested) { bail!("selected track row was not measured"); }
                Ok(Row { measurement, outcome })
            }).collect::<Result<Vec<_>>>()?;
            results.push(TrackResult { identity: track.identity.clone(), rows, against_reference: unavailable_comparison(request.comparisons, None), alignment: None });
            tracks.push(track);
        }
        let album_rows = if programme.album {
            let mut rows = Vec::new();
            for measurement in Measurement::ALL.into_iter().filter(|m| request.measurements.contains(*m)) {
                check(self.cancel)?;
                let outcome = if tracks.iter().any(|t| unsupported_loudness(&t.identity.format, measurement)) { Outcome::CantTell(ROLE_REASON.to_owned()) }
                    else if measurement == Measurement::LoudnessRange && tracks.len() > 1 { self.album_range(&tracks)? }
                    else {
                        let reports = tracks.iter().map(|t| t.records.iter().find(|r| r.selection().contains(measurement)).context("album row coverage missing")).collect::<Result<Vec<_>>>()?;
                        Track::measure_album(&reports, measurement, request.noise_view)?
                    };
                rows.push(Row { measurement, outcome });
            }
            Some(rows)
        } else { None };
        Ok(Measured { tracks, result: ProgrammeResult { tracks: results, album_rows, album_against_reference: programme.album.then(|| unavailable_comparison(request.comparisons, None)) } })
    }
    fn track(&mut self, track: &mut Logical, request: &Request) -> Result<()> {
        let selected = Measurements::new(&Measurement::ALL.into_iter().filter(|m| request.measurements.contains(*m) && !unsupported_loudness(&track.identity.format, *m)).collect::<Vec<_>>());
        if selected.bits() == 0 { return Ok(()); }
        let key = cache::key("track-statistics", &(&track.span.key, request.settings))?;
        let mut records = self.store.read::<Vec<Track>>("track", &key)?.unwrap_or_default();
        let mut covered = 0;
        if records.iter().any(|r| {
            let valid = r.validate_cached().is_ok() && r.format() == &track.identity.format && r.frames() == track.identity.frames
                && r.settings() == request.settings && covered & r.selection().bits() == 0;
            covered |= r.selection().bits(); !valid
        }) { records.clear(); covered = 0; }
        let missing = Measurements::from_bits(selected.bits() & !covered).context("invalid measurement mask")?;
        if missing.bits() != 0 {
            let map = self.map(&track.span)?;
            let samples = track.span.samples(&map)?;
            let mut analyzer = Analyzer::new(track.identity.format.clone(), missing, request.settings)?;
            let mut frames = 0_u64;
            for chunk in samples.chunks(track.span.chunks()) {
                check(self.cancel)?;
                analyzer.push_interleaved(chunk)?;
                frames += (chunk.len() / track.identity.format.channels) as u64;
                self.progress.send_replace(Progress::Measuring { path: track.identity.path.clone(), frames, total: track.identity.frames });
            }
            let record = analyzer.finish()?;
            record.validate_cached()?;
            records.push(record);
            self.store.write("track", &key, &records, self.cancel)?;
            self.diagnostics.track_passes += 1;
            self.diagnostics.measured_rows += u64::from(missing.bits().count_ones());
        }
        track.records = records;
        Ok(())
    }
    fn album_range(&mut self, tracks: &[Logical]) -> Result<Outcome<Value>> {
        let first = &tracks[0].identity.format;
        let compatible = tracks.iter().all(|t| t.identity.format.channels == first.channels
            && t.identity.format.loudness_roles == first.loudness_roles);
        let rate = tracks.iter().map(|t| t.identity.format.sample_rate).max().context("empty album")?;
        let mixed_rates = tracks.iter().any(|t| t.identity.format.sample_rate != rate);
        let conversion = if compatible && mixed_rates { Some(self.converter()?.identity.clone()) } else { None };
        let key = cache::key("continuous-album-range-v2", &(
            tracks.iter().map(|t| &t.span.key).collect::<Vec<_>>(), rate, &conversion))?;
        if let Some(result) = self.store.read("album-range", &key)? { return Ok(result); }
        let result = if !compatible {
            Outcome::CantTell("continuous album LRA requires matching channel roles".to_owned())
        } else {
            let mut range = ContinuousRange::default();
            for (i, track) in tracks.iter().enumerate() {
                self.progress.send_replace(Progress::AlbumRange { completed: i, total: tracks.len() });
                let span = self.converted(track, rate)?;
                range.begin_track(&span.meta.format)?;
                let map = self.map(&span)?;
                for chunk in span.samples(&map)?.chunks(span.chunks()) { check(self.cancel)?; range.push_interleaved(chunk)?; }
            }
            self.diagnostics.album_range_passes += 1;
            range.finish()?
        };
        self.store.write("album-range", &key, &result, self.cancel)?;
        Ok(result)
    }
    fn converter(&mut self) -> Result<&Converter> {
        if self.converter.is_none() { self.converter = Some(Converter::new(&self.store.options.sox_program, self.cancel)?); }
        Ok(self.converter.as_ref().expect("converter initialized"))
    }
    fn converted(&mut self, track: &Logical, rate: u32) -> Result<Span> {
        if track.span.meta.format.sample_rate == rate { return Ok(track.span.clone()); }
        let identity = self.converter()?.identity.clone();
        let id = cache::key("converted-span", &(&track.span.key, rate, &identity))?;
        let meta = match self.store.pcm_meta(&id)? {
            Some(meta) => meta,
            None => {
                let map = self.map(&track.span)?;
                let samples = track.span.samples(&map)?;
                let converter = self.converter.as_ref().expect("converter initialized");
                let meta = converter.convert(&mut self.store, &id, &track.span.meta, samples, rate, &track.identity.path, self.cancel, self.progress)?;
                self.diagnostics.resamples += 1; self.verified.insert(id.clone()); meta
            }
        };
        if meta.format.sample_rate != rate || meta.format.channels != track.identity.format.channels { bail!("invalid converted PCM metadata"); }
        Ok(Span { key: id.clone(), id, start: 0, frames: meta.frames, meta })
    }
    fn compare(&mut self, b: &mut Measured, a: &Measured, source: ReferenceSource, selection: ComparisonMeasurements, policy: Option<SameAudioPolicy>) -> Result<()> {
        let album = b.result.album_rows.is_some();
        let pairing = pair_tracks(a, b);
        let indices = match pairing {
            Ok(indices) => indices,
            Err(reason) => {
                for t in &mut b.result.tracks {
                    t.against_reference = unavailable_comparison(selection, Some(&reason));
                    for row in &mut t.against_reference {
                        if row.measurement == ComparisonMeasurement::TrackLevels { row.outcome = Outcome::NotApplicable; }
                    }
                }
                if album { b.result.album_against_reference = Some(unavailable_comparison(selection, Some(&reason))); }
                return Ok(());
            }
        };
        use ComparisonMeasurement as M;
        let effective = if album { selection } else { ComparisonMeasurements::from_bits(selection.bits() & !ComparisonMeasurements::new(&[M::TrackLevels]).bits()) };
        if effective.bits() == 0 { return Ok(()); }
        // The hidden dependency is persisted like an ordinary measured row,
        // but report_for and the album reducer expose only the visible mask.
        let needed = if effective.contains(M::SameAudio) {
            ComparisonMeasurements::from_bits(effective.bits() | ComparisonMeasurements::new(&[M::NullDepth]).bits())
        } else { effective };
        // The reference controls the common clock. For mixed-rate reference
        // albums select its highest native rate, not a different rate per pair.
        let rate = a.tracks.iter().map(|t| t.identity.format.sample_rate).max().context("empty reference")?;
        let mut records = Vec::with_capacity(indices.len());
        for (bi, ai) in indices.into_iter().enumerate() {
            check(self.cancel)?;
            self.progress.send_replace(Progress::Comparing { completed: bi, total: b.tracks.len() });
            let at = &a.tracks[ai]; let bt = &b.tracks[bi];
            let conversion = if at.identity.format.sample_rate != rate || bt.identity.format.sample_rate != rate { Some(self.converter()?.identity.clone()) } else { None };
            let key = cache::key("ordered-pair-null-evidence-v2", &(&at.span.key, &bt.span.key, rate, source, &conversion))?;
            let mut cached = self.store.read::<cmp::PairStatistics>("pair", &key)?;
            if cached.as_ref().is_some_and(|r| r.report().duration.sample_rate != rate) { cached = None; }
            let missing = ComparisonMeasurements::from_bits(needed.bits() & !cached.as_ref().map_or(0, |r| r.selection().bits()));
            if missing.bits() != 0 {
                let aa = self.converted(at, rate)?; let bb = self.converted(bt, rate)?;
                let am = self.map(&aa)?; let bm = self.map(&bb)?;
                let pair = cmp::Pair { reference: cmp::Recording { format: &aa.meta.format, samples: aa.samples(&am)? }, recording: cmp::Recording { format: &bb.meta.format, samples: bb.samples(&bm)? }, reference_source: source };
                let mut extra = cmp::measure_pair_statistics(pair, missing, &|| self.cancel.is_cancelled())?;
                if missing.contains(M::SameAudio) {
                    if at.identity.format.sample_rate != bt.identity.format.sample_rate { extra.mark_original_rate_mismatch(); }
                    else if at.identity.format.sample_rate != rate {
                        // Identity belongs to the original PCM, not SoX's
                        // potentially lossy internal representation.
                        let ma = self.map(&at.span)?; let mb = self.map(&bt.span)?;
                        let original = cmp::Pair { reference: cmp::Recording { format: &at.span.meta.format, samples: at.span.samples(&ma)? }, recording: cmp::Recording { format: &bt.span.meta.format, samples: bt.span.samples(&mb)? }, reference_source: source };
                        let exact = cmp::compare(original, ComparisonMeasurements::new(&[M::SameAudio]))?;
                        extra.set_original_same_audio(exact.same_audio);
                    }
                }
                if let Some(record) = &mut cached { record.merge(extra)?; } else { cached = Some(extra); }
                self.store.write("pair", &key, cached.as_ref().context("missing pair result")?, self.cancel)?;
                self.diagnostics.comparison_passes += 1;
                self.diagnostics.compared_rows += u64::from(missing.bits().count_ones());
            }
            let mut record = cached.context("missing comparison record")?;
            if effective.contains(M::SameAudio) {
                record = record.with_same_audio_policy(policy.context("missing Same Audio policy")?);
            }
            let report = record.report_for(effective);
            let mut rows = track_comparison_rows(&report, selection);
            for row in &mut rows { if row.measurement == M::TrackLevels { row.outcome = Outcome::NotApplicable; } }
            b.result.tracks[bi].against_reference = rows;
            if !matches!(report.alignment, Outcome::NotRequested) { b.result.tracks[bi].alignment = Some(report.alignment); }
            if album { records.push(record); }
        }
        if album { b.result.album_against_reference = Some(album_comparison_rows(cmp::compare_album_statistics(records, effective)?, selection)); }
        Ok(())
    }
}

fn pair_tracks(a: &Measured, b: &Measured) -> std::result::Result<Vec<usize>, String> {
    let album = a.result.album_rows.is_some();
    if album != b.result.album_rows.is_some() || a.tracks.len() != b.tracks.len() { return Err("reference and recording programme membership differs".to_owned()); }
    if !album { return Ok(vec![0]); }
    let mut by_number = BTreeMap::new();
    for (i, t) in a.tracks.iter().enumerate() {
        let number = t.identity.track_number.ok_or("reference album lacks a track number")?;
        if by_number.insert((t.identity.disc_number, number), i).is_some() { return Err("duplicate reference disc/track number".to_owned()); }
    }
    let mut pairs = Vec::new();
    for t in &b.tracks {
        let number = t.identity.track_number.ok_or("recording album lacks a track number")?;
        let i = by_number.remove(&(t.identity.disc_number, number)).ok_or("album disc/track numbers do not pair uniquely")?;
        let ad = a.tracks[i].identity.frames as f64 / f64::from(a.tracks[i].identity.format.sample_rate);
        let bd = t.identity.frames as f64 / f64::from(t.identity.format.sample_rate);
        if (ad - bd).abs() > 0.25_f64.max(ad.min(bd) * 0.02) { return Err(format!("duration mismatch at disc {} track {}", t.identity.disc_number, number)); }
        pairs.push(i);
    }
    Ok(pairs)
}
