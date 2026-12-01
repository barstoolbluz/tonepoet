//! Real decoder / private cache / native DSP / real SoX integration gates.
//! No mocked measurements, no skipped sample-rate conversion test.
use std::{fs, io::Write, path::{Path, PathBuf}};
use tonepoet::advanced_analysis::*;
use audioscopy::{BitDepth, comparison::SameAudio};
use tonepoet::advanced_analysis::{Measurement as M, ComparisonMeasurement as C};

fn wav(path: &Path, rate: u32, channels: u16, seconds: u32, fixture: impl Fn(u32) -> i16) {
    let bytes = rate * seconds * u32::from(channels) * 2;
    let mut f = std::io::BufWriter::new(fs::File::create(path).unwrap());
    f.write_all(b"RIFF").unwrap(); f.write_all(&(bytes + 36).to_le_bytes()).unwrap();
    f.write_all(b"WAVEfmt ").unwrap(); f.write_all(&16_u32.to_le_bytes()).unwrap();
    f.write_all(&1_u16.to_le_bytes()).unwrap(); f.write_all(&channels.to_le_bytes()).unwrap();
    f.write_all(&rate.to_le_bytes()).unwrap(); f.write_all(&(rate * u32::from(channels) * 2).to_le_bytes()).unwrap();
    f.write_all(&(channels * 2).to_le_bytes()).unwrap(); f.write_all(&16_u16.to_le_bytes()).unwrap();
    f.write_all(b"data").unwrap(); f.write_all(&bytes.to_le_bytes()).unwrap();
    for i in 0..rate * seconds { let v = fixture(i).to_le_bytes(); for _ in 0..channels { f.write_all(&v).unwrap(); } }
    f.flush().unwrap();
}
fn source(path: &Path, rate: u32, channels: u16) {
    wav(path, rate, channels, 4, |i| {
        if i >= rate && i < 3 * rate {
            let t = f64::from(i) / f64::from(rate);
            (6.0 * (std::f64::consts::TAU * 80.0 * t).sin() + 8.0 * (std::f64::consts::TAU * 22_000.0 * t).sin()).round() as i16
        } else {
            let mut v = i.wrapping_mul(747796405).wrapping_add(2891336453);
            v = ((v >> ((v >> 28) + 4)) ^ v).wrapping_mul(277803737);
            (((v >> 22) ^ v) as i16) / 2
        }
    });
}
fn row(rows: &[Row], m: M) -> &Outcome<Value> { &rows.iter().find(|r| r.measurement == m).unwrap().outcome }
fn scalar(rows: &[Row], m: M) -> f64 { match row(rows,m) { Outcome::Value(Value::Scalar(v)) => *v, x => panic!("{m:?}: {x:?}") } }
fn comparison(rows: &[ComparisonRow], m: C) -> &Outcome<ComparisonValue> { &rows.iter().find(|r| r.measurement == m).unwrap().outcome }
fn entries(path: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out: Vec<_> = fs::read_dir(path).unwrap().map(|p| { let p = p.unwrap().path(); let data = fs::read(&p).unwrap(); (p,data) }).collect();
    out.sort_by(|a,b| a.0.cmp(&b.0)); out
}
fn setup() -> (tempfile::TempDir, PathBuf, AdvancedAnalysis) {
    let root = tempfile::tempdir().unwrap(); let library = root.path().join("library"); fs::create_dir(&library).unwrap();
    let service = AdvancedAnalysis::with_storage(root.path().join("private"), Options::default());
    (root, library, service)
}
async fn run(service: &AdvancedAnalysis, request: Request) -> AnalysisResult { service.start(request).unwrap().finish().await.unwrap() }

#[tokio::test]
async fn known_file_incremental_noise_and_library_immutability() {
    let (_root, library, service) = setup(); let path = library.join("01 - fixture.wav"); source(&path,48_000,2);
    let before = entries(&library);
    let mut request = Request::new(Input::File(path.clone()));
    request.measurements = Measurements::new(&[M::BitsInUse, M::Correlation, M::NoiseFloor]);
    let cold = run(&service, request.clone()).await;
    let rows = &cold.programme.tracks[0].rows;
    assert_eq!(cold.diagnostics.decodes,1); assert_eq!(cold.diagnostics.measured_rows,3);
    assert!(matches!(row(rows,M::BitsInUse), Outcome::Value(Value::Bits(BitDepth::Integer { declared: Some(16), used: 16, .. }))));
    assert!((scalar(rows,M::Correlation)-1.0).abs() < 1e-12);
    let noise = scalar(rows,M::NoiseFloor); assert!(noise < -65.0 && noise > -100.0);
    let reopened = AdvancedAnalysis::with_storage(service.storage_path().to_owned(), Options::default());
    let warm = run(&reopened, request.clone()).await;
    assert_eq!(warm.diagnostics, Diagnostics::default()); assert_eq!(warm.programme,cold.programme);
    request.measurements = Measurements::all();
    let wide = run(&reopened, request.clone()).await;
    assert_eq!(wide.diagnostics.decodes,0); assert_eq!(wide.diagnostics.measured_rows,22);
    assert_eq!(wide.programme.tracks[0].rows.len(),25);
    for r in &wide.programme.tracks[0].rows { assert!(!matches!(r.outcome, Outcome::NotRequested)); }
    assert_eq!(row(&wide.programme.tracks[0].rows,M::NoiseFloor),row(rows,M::NoiseFloor));
    request.noise_view = NoiseView { weighting: Weighting::Unweighted, band: Band::ToNyquist };
    let band = run(&reopened, request.clone()).await;
    assert_eq!(band.diagnostics, Diagnostics::default());
    assert!(scalar(&band.programme.tracks[0].rows,M::NoiseFloor) > noise + 1.0);
    request.noise_view.weighting = Weighting::A;
    let weighted = run(&reopened, request.clone()).await;
    assert_eq!(weighted.diagnostics, Diagnostics::default());
    assert_ne!(scalar(&weighted.programme.tracks[0].rows,M::NoiseFloor),scalar(&band.programme.tracks[0].rows,M::NoiseFloor));
    assert_eq!(entries(&library),before);
    source(&path,48_000,1); // different source generation, no stale stereo result
    let changed = run(&reopened, request).await;
    assert_eq!(changed.diagnostics.decodes,1);
    assert_eq!(row(&changed.programme.tracks[0].rows,M::Correlation),&Outcome::NotApplicable);
}

#[tokio::test]
async fn ordered_album_cache_extension_and_comparison() {
    let (root, library, service) = setup();
    let a = library.join("02 - second.wav"); let b = library.join("01 - first.wav");
    source(&a,48_000,2); source(&b,48_000,2);
    let before = entries(&library);
    let mut request = Request::new(Input::File(a.clone())); request.measurements = Measurements::all();
    run(&service,request.clone()).await;
    request.input = Input::AlbumDirectory(library.clone());
    let album = run(&service,request.clone()).await;
    assert_eq!(album.diagnostics.decodes,1); assert_eq!(album.diagnostics.measured_rows,25);
    assert_eq!(album.diagnostics.album_range_passes,1);
    assert_eq!(album.programme.tracks[0].identity.track_number,Some(1));
    let rows = album.programme.album_rows.as_ref().unwrap(); assert_eq!(rows.len(),25);
    assert!((scalar(rows,M::Correlation)-1.0).abs() < 1e-12);
    let warm = run(&service,request.clone()).await; assert_eq!(warm.diagnostics,Diagnostics::default());
    let reference = root.path().join("reference"); fs::create_dir(&reference).unwrap();
    fs::copy(&a,reference.join("02 - ref.wav")).unwrap(); fs::copy(&b,reference.join("01 - ref.wav")).unwrap();
    let reference_before = entries(&reference);
    request.reference = Some(Reference { input: Input::AlbumDirectory(reference), source: ReferenceSource::Digital });
    request.comparisons = ComparisonMeasurements::new(&[C::NullDepth,C::SameAudio]);
    request.same_audio_policy = Some(SameAudioPolicy::new(-100.0, 0.01).unwrap());
    let paired = run(&service,request.clone()).await;
    assert_eq!(paired.diagnostics.decodes,2); assert_eq!(paired.diagnostics.compared_rows,4);
    let cmp = paired.programme.album_against_reference.as_ref().unwrap();
    assert_eq!(comparison(cmp,C::NullDepth),&Outcome::Value(ComparisonValue::Scalar(f64::NEG_INFINITY)));
    assert!(matches!(comparison(cmp,C::SameAudio),Outcome::Value(ComparisonValue::SameAudioCount(c)) if c.same==2 && c.total==2));
    request.comparisons = ComparisonMeasurements::all();
    let wide = run(&service,request.clone()).await;
    assert_eq!(wide.diagnostics.decodes,0); assert_eq!(wide.diagnostics.compared_rows,12);
    let cmp = wide.programme.album_against_reference.as_ref().unwrap(); assert_eq!(cmp.len(),8);
    assert_eq!(comparison(cmp,C::TrackLevels),&Outcome::Value(ComparisonValue::Scalar(0.0)));
    assert!(wide.reference.as_ref().unwrap().album_against_reference.as_ref().unwrap().iter().all(|r| matches!(r.outcome,Outcome::NotApplicable)));
    let warm = run(&service,request).await; assert_eq!(warm.diagnostics,Diagnostics::default());
    assert_eq!(warm.programme,wide.programme); assert_eq!(entries(&library),before);
    assert_eq!(entries(&root.path().join("reference")),reference_before);
}

#[tokio::test]
async fn cue_one_decode_and_real_sample_rate_conversion() {
    let (_root, library, service) = setup();
    let carrier = library.join("image.wav"); source(&carrier,48_000,2);
    let cue = library.join("image.cue");
    fs::write(&cue,"FILE \"image.wav\" WAVE\n  TRACK 01 AUDIO\n    INDEX 01 00:00:00\n  TRACK 02 AUDIO\n    INDEX 01 00:02:00\n").unwrap();
    let mut request = Request::new(Input::Cue(cue)); request.measurements = Measurements::new(&[M::Correlation]);
    let result = run(&service,request.clone()).await; assert_eq!(result.diagnostics.decodes,1); assert_eq!(result.diagnostics.track_passes,2);
    assert_eq!(result.programme.tracks[0].identity.frames,96_000); assert_eq!(result.programme.tracks[1].identity.start_frame,96_000);
    assert_eq!(run(&service,request).await.diagnostics,Diagnostics::default());
    let a = library.join("a.wav"); let b = library.join("b.wav");
    for (p,rate) in [(&a,48_000_u32),(&b,96_000_u32)] {
        wav(p,rate,1,4, |i| {
            let t = f64::from(i)/f64::from(rate);
            (0..23).map(|k| { let f = 173.0 + 33.3 * f64::from(k*k); (std::f64::consts::TAU * f * t + f64::from(k)).sin() * 300.0 }).sum::<f64>().round() as i16
        });
    }
    let before = entries(&library);
    let mut request = Request::new(Input::File(b)); request.measurements=Measurements::new(&[M::Correlation]);
    request.reference=Some(Reference { input: Input::File(a), source: ReferenceSource::AnalogOrUnknown });
    request.comparisons=ComparisonMeasurements::new(&[C::NullDepth,C::SameAudio,C::TimingDrift,C::TrackLevels]);
    request.same_audio_policy = Some(SameAudioPolicy::new(-35.0, 0.01).unwrap());
    let result=run(&service,request.clone()).await;
    assert_eq!(result.diagnostics.resamples,1); assert_eq!(result.diagnostics.decodes,2);
    let rows=&result.programme.tracks[0].against_reference;
    assert_eq!(comparison(rows,C::SameAudio),&Outcome::Value(ComparisonValue::SameAudio(SameAudio::SameWithinNull)));
    assert!(matches!(comparison(rows,C::TimingDrift),Outcome::CantTell(reason) if reason.contains("not declared digital")));
    assert_eq!(comparison(rows,C::TrackLevels),&Outcome::NotApplicable);
    assert!(matches!(comparison(rows,C::NullDepth),Outcome::Value(ComparisonValue::Scalar(v)) if *v < -35.0));
    assert_eq!(run(&service,request).await.diagnostics,Diagnostics::default());
    assert_eq!(entries(&library),before);
}

#[tokio::test]
async fn cache_inside_library_rejected_before_write_and_cancellation() {
    let (_root, library, service) = setup(); let p = library.join("one.wav"); source(&p,48_000,1);
    let forbidden = library.join("forbidden");
    let bad = AdvancedAnalysis::with_storage(forbidden.clone(),Options::default());
    let request = Request::new(Input::File(p));
    assert!(bad.start(request.clone()).unwrap().finish().await.is_err()); assert!(!forbidden.exists());
    fs::create_dir_all(service.storage_path()).unwrap();
    let lock = fs::OpenOptions::new().create(true).read(true).write(true).truncate(false).open(service.storage_path().join("job.lock")).unwrap();
    fs2::FileExt::lock_exclusive(&lock).unwrap();
    let job = service.start(request).unwrap(); job.cancel();
    let error = tokio::time::timeout(std::time::Duration::from_secs(3),job.finish()).await.unwrap().unwrap_err();
    assert!(error.to_string().contains("cancelled"));
    fs2::FileExt::unlock(&lock).unwrap();
}

fn command_ok(command: &mut std::process::Command) -> Vec<u8> {
    let output = command.output().unwrap();
    assert!(output.status.success(), "{command:?}: {}", String::from_utf8_lossy(&output.stderr));
    output.stdout
}
fn independent_pcm(path: &Path) -> Vec<f64> {
    let bytes = command_ok(std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-i"]).arg(path)
        .args(["-map", "0:a:0", "-c:a", "pcm_f64le", "-f", "f64le", "pipe:1"]));
    assert_eq!(bytes.len() % 8, 0);
    bytes.chunks_exact(8).map(|b| f64::from_le_bytes(b.try_into().unwrap())).collect()
}

#[tokio::test]
async fn companded_pcm_and_linear_lattices() {
    let (root, library, service) = setup();
    let original = root.path().join("source.wav");
    source(&original, 48000, 2);
    for (codec, depth, ext) in [
        ("pcm_mulaw", None, "wav"), ("pcm_alaw", None, "wav"),
        ("pcm_u8", Some(8), "wav"), ("pcm_s16le", Some(16), "wav"),
        ("pcm_s24le", Some(24), "wav"), ("pcm_s32le", Some(32), "wav"),
        ("flac", Some(24), "flac"),
    ] {
        let path = library.join(format!("{codec}.{ext}"));
        let mut cmd = std::process::Command::new("ffmpeg");
        cmd.args(["-v", "error", "-y", "-i"]).arg(&original).args(["-c:a", codec]);
        if codec == "flac" { cmd.args(["-sample_fmt", "s32", "-bits_per_raw_sample", "24"]); }
        command_ok(cmd.arg(&path));
        let before = entries(&library);
        let mut request = Request::new(Input::File(path.clone()));
        request.measurements = Measurements::new(&[M::Correlation]);
        let ordinary = run(&service, request.clone()).await;
        assert_eq!(ordinary.diagnostics.decodes, 1);
        let track = &ordinary.programme.tracks[0];
        let samples = independent_pcm(&path);
        assert_eq!(track.identity.frames, 192000);
        assert_eq!(samples.len(), 384000);
        let encoding = depth.map_or(Encoding::Float, Encoding::Integer);
        assert_eq!(track.identity.format.encoding, encoding, "{codec}");
        let mut format = track.identity.format.clone();
        format.encoding = encoding;
        request.measurements = Measurements::new(&[M::Correlation, M::BitsInUse]);
        let mut analyzer = audioscopy::Analyzer::new(format, request.measurements, request.settings).unwrap();
        analyzer.push_interleaved(&samples).unwrap();
        let direct = analyzer.finish().unwrap();
        let reopened = AdvancedAnalysis::with_storage(service.storage_path().to_owned(), Options::default());
        let wide = run(&reopened, request.clone()).await;
        assert_eq!(wide.diagnostics.decodes, 0);
        assert_eq!(wide.diagnostics.measured_rows, 1);
        let rows = &wide.programme.tracks[0].rows;
        for m in [M::Correlation, M::BitsInUse] {
            assert_eq!(row(rows,m), &direct.measure(m,request.noise_view), "{codec} {m:?}");
        }
        assert_eq!(row(rows,M::Correlation),row(&track.rows,M::Correlation));
        assert!(matches!(row(rows,M::BitsInUse),Outcome::Value(Value::Bits(BitDepth::Integer { declared, .. })) if *declared == depth));
        assert_eq!(run(&reopened,request).await.diagnostics,Diagnostics::default());
        assert_eq!(entries(&library),before);
    }
}

fn wav24(path: &Path, rate: u32, samples: &[f64]) {
    let bytes = u32::try_from(samples.len() * 3).unwrap();
    let mut f = std::io::BufWriter::new(fs::File::create(path).unwrap());
    f.write_all(b"RIFF").unwrap(); f.write_all(&(bytes + 36 + bytes % 2).to_le_bytes()).unwrap();
    f.write_all(b"WAVEfmt ").unwrap(); f.write_all(&16_u32.to_le_bytes()).unwrap();
    f.write_all(&1_u16.to_le_bytes()).unwrap(); f.write_all(&1_u16.to_le_bytes()).unwrap();
    f.write_all(&rate.to_le_bytes()).unwrap(); f.write_all(&(rate * 3).to_le_bytes()).unwrap();
    f.write_all(&3_u16.to_le_bytes()).unwrap(); f.write_all(&24_u16.to_le_bytes()).unwrap();
    f.write_all(b"data").unwrap(); f.write_all(&bytes.to_le_bytes()).unwrap();
    for &x in samples { f.write_all(&((x * 8388608.0).round_ties_even() as i32).to_le_bytes()[..3]).unwrap(); }
    if bytes % 2 != 0 { f.write_all(&[0]).unwrap(); }
    f.flush().unwrap();
}

#[tokio::test]
async fn rounded_gain_policy_incremental_in_both_orders() {
    let (root, library, service) = setup();
    let a = library.join("01 - a.wav"); let b = library.join("01 - b.wav");
    let rate = 48000;
    let source: Vec<f64> = (0..rate * 4).map(|i| {
        let t = f64::from(i) / f64::from(rate);
        let env = 0.74 + 0.19 * (std::f64::consts::TAU * 0.71 * t).sin();
        let x = env * (0.18 * (std::f64::consts::TAU * (113.7*t+3.21*t*t)).sin()
            + 0.12 * (std::f64::consts::TAU * (379.1*t+7.13*t*t)).cos()
            + 0.08 * (std::f64::consts::TAU * (727.3*t+11.61*t*t)).sin());
        (x * 8388608.0).round_ties_even() / 8388608.0
    }).collect();
    wav24(&a, rate, &source);
    wav24(&b, rate, &source.iter().map(|&x| x * 10_f64.powf(-6.0/20.0)).collect::<Vec<_>>());
    let before = entries(&library);
    let mut request = Request::new(Input::File(b.clone()));
    request.measurements = Measurements::default();
    request.reference = Some(Reference { input: Input::File(a.clone()), source: ReferenceSource::Digital });
    request.comparisons = ComparisonMeasurements::new(&[C::SameAudio]);
    let err = service.start(request.clone()).unwrap().finish().await.unwrap_err();
    assert!(err.to_string().contains("explicit null-depth"));
    request.same_audio_policy = Some(SameAudioPolicy::new(-100.0, 0.001).unwrap());
    let first = run(&service, request.clone()).await;
    assert_eq!(first.diagnostics.decodes,2);
    assert_eq!(first.diagnostics.comparison_passes,1);
    assert_eq!(first.programme.tracks[0].against_reference.len(),1);
    let gain_result = comparison(&first.programme.tracks[0].against_reference,C::SameAudio);
    assert!(matches!(gain_result,Outcome::Value(ComparisonValue::SameAudio(SameAudio::SameAfterGain { gain })) if (*gain - 10_f64.powf(-6.0/20.0)).abs() < 1e-7));
    request.comparisons = ComparisonMeasurements::new(&[C::SameAudio,C::NullDepth]);
    let reopened = AdvancedAnalysis::with_storage(service.storage_path().to_owned(),Options::default());
    let wide = run(&reopened,request.clone()).await;
    assert_eq!(wide.diagnostics,Diagnostics::default());
    let rows = &wide.programme.tracks[0].against_reference;
    assert_eq!(comparison(rows,C::SameAudio),gain_result);
    let depth = match comparison(rows,C::NullDepth) { Outcome::Value(ComparisonValue::Scalar(v)) => *v, other => panic!("{other:?}") };
    assert!(depth < -110.0 && depth.is_finite());
    request.same_audio_policy = Some(SameAudioPolicy::new(depth-2.0,0.001).unwrap());
    let strict = run(&reopened,request.clone()).await;
    assert_eq!(strict.diagnostics,Diagnostics::default());
    assert_eq!(comparison(&strict.programme.tracks[0].against_reference,C::SameAudio),&Outcome::Value(ComparisonValue::SameAudio(SameAudio::Different)));
    let other = AdvancedAnalysis::with_storage(root.path().join("other-cache"),Options::default());
    request.comparisons = ComparisonMeasurements::new(&[C::NullDepth]);
    let null_first = run(&other,request.clone()).await;
    assert_eq!(null_first.diagnostics.compared_rows,1);
    request.comparisons = ComparisonMeasurements::new(&[C::SameAudio,C::NullDepth]);
    request.same_audio_policy = Some(SameAudioPolicy::new(-100.0,0.001).unwrap());
    let extended = run(&other,request.clone()).await;
    assert_eq!(extended.diagnostics.decodes,0);
    assert_eq!(extended.diagnostics.compared_rows,1);
    assert_eq!(extended.programme,wide.programme);
    request.input = Input::AlbumFiles(vec![b]);
    request.reference.as_mut().unwrap().input = Input::AlbumFiles(vec![a]);
    let album = run(&other,request).await;
    assert_eq!(album.diagnostics,Diagnostics::default());
    assert!(matches!(comparison(album.programme.album_against_reference.as_ref().unwrap(),C::SameAudio),Outcome::Value(ComparisonValue::SameAudioCount(c)) if c.same==0 && c.same_after_gain==1 && c.total==1));
    assert_eq!(entries(&library),before);
}

#[tokio::test]
async fn mixed_rate_album_lra_matches_continuous_sox_reference() {
    let (root, library, service) = setup();
    let a = library.join("01 - low clock.wav"); let b = library.join("02 - high clock.wav");
    for (path,rate,phase) in [(&a,44100_u32,0.0_f64),(&b,48000,3.0)] {
        wav(path,rate,2,12,|i| {
            let t = f64::from(i)/f64::from(rate);
            let level = if (t+phase)%8.0 < 4.0 { 1100.0 } else { 12000.0 };
            (level * (std::f64::consts::TAU*997.0*t).sin()).round() as i16
        });
    }
    let before = entries(&library);
    let mut request = Request::new(Input::AlbumFiles(vec![a.clone(),b.clone()]));
    request.measurements = Measurements::new(&[M::LoudnessRange]);
    let album = run(&service,request.clone()).await;
    assert_eq!(album.diagnostics.decodes,2); assert_eq!(album.diagnostics.resamples,1);
    assert_eq!(album.diagnostics.album_range_passes,1);
    let converted = root.path().join("converted.raw");
    command_ok(std::process::Command::new("sox").args(["-D","-V2"]).arg(&a)
        .args(["-t","f64","-L","-r","48000"]).arg(&converted).args(["rate","-v","48000"]));
    let raw = fs::read(&converted).unwrap();
    let aa: Vec<_> = raw.chunks_exact(8).map(|x| f64::from_le_bytes(x.try_into().unwrap())).collect();
    let bb = independent_pcm(&b);
    assert_eq!(aa.len(), 48000*12*2); assert_eq!(bb.len(), aa.len());
    let format = Format { sample_rate: 48000, encoding: Encoding::Float,
        ..album.programme.tracks[0].identity.format.clone() };
    let expected = |ordered: [&[f64]; 2]| {
        let mut meter = audioscopy::ContinuousRange::default();
        for samples in ordered { meter.begin_track(&format).unwrap(); meter.push_interleaved(samples).unwrap(); }
        match meter.finish().unwrap() { Outcome::Value(Value::Scalar(v)) => v, other => panic!("{other:?}") }
    };
    let actual = scalar(album.programme.album_rows.as_ref().unwrap(),M::LoudnessRange);
    assert!((actual - expected([&aa,&bb])).abs() < 0.01);
    let reopened = AdvancedAnalysis::with_storage(service.storage_path().to_owned(),Options::default());
    assert_eq!(run(&reopened,request.clone()).await.diagnostics,Diagnostics::default());
    for (index,path) in [(0,&a),(1,&b)] {
        request.input = Input::AlbumFiles(vec![path.clone()]);
        let single = run(&reopened,request.clone()).await;
        assert_eq!(single.diagnostics,Diagnostics::default());
        assert_eq!(single.programme.tracks[0],album.programme.tracks[index]);
        assert_eq!(row(single.programme.album_rows.as_ref().unwrap(),M::LoudnessRange),row(&album.programme.tracks[index].rows,M::LoudnessRange));
    }
    // Programme order is determined by disc/track metadata, not input order.
    // Reverse it with independently named copies in a separate folder.
    let reversed = root.path().join("reversed"); fs::create_dir(&reversed).unwrap();
    fs::copy(&b,reversed.join("01 - high clock.wav")).unwrap();
    fs::copy(&a,reversed.join("02 - low clock.wav")).unwrap();
    let reversed_before = entries(&reversed);
    request.input = Input::AlbumDirectory(reversed.clone());
    let result = run(&reopened,request.clone()).await;
    assert!((scalar(result.programme.album_rows.as_ref().unwrap(),M::LoudnessRange)-expected([&bb,&aa])).abs()<0.01);
    assert_eq!(entries(&reversed),reversed_before);
    assert_eq!(entries(&library),before);
    // Add a member at the existing common clock: only its native measurement
    // is new. The low-clock conversion remains reusable across programmes.
    let c = library.join("03 - additional.wav");
    wav(&c,48000,2,6,|i| (6000.0*(std::f64::consts::TAU*997.0*f64::from(i)/48000.0).sin()).round() as i16);
    let extended_before = entries(&library);
    request.input = Input::AlbumFiles(vec![a,b,c]);
    let extended = run(&reopened,request.clone()).await;
    assert_eq!(extended.diagnostics.decodes,1);
    assert_eq!(extended.diagnostics.measured_rows,1);
    assert_eq!(extended.diagnostics.resamples,0);
    assert_eq!(extended.diagnostics.album_range_passes,1);
    assert_eq!(extended.programme.tracks[..2],album.programme.tracks[..]);
    assert_eq!(run(&reopened,request).await.diagnostics,Diagnostics::default());
    assert_eq!(entries(&library),extended_before);
}
