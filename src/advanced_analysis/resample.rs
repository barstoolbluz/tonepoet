//! SoX is the only sample-rate converter. Keep the converted representation
//! separate from native PCM; never use it for native-depth measurements.
use super::{cache::{self, PcmMeta, PcmWriter, Stamp, Store}, check, Encoding, Progress};
use anyhow::{bail, Context, Result};
use std::{fs::File, io::{BufReader, BufWriter, Read, Write}, path::{Path, PathBuf}, process::{Command, Stdio}, time::Duration};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

pub(super) struct Converter { program: PathBuf, stamp: Stamp, pub identity: String }
impl Converter {
    pub fn new(program: &Path, cancel: &CancellationToken) -> Result<Self> {
        check(cancel)?;
        let program = if program.components().count() > 1 || program.is_absolute() { program.canonicalize()? }
            else {
                std::env::var_os("PATH").into_iter().flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
                    .map(|p| p.join(program)).find(|p| p.is_file())
                    .context("SoX executable not found; sample-rate conversion requires SoX")?.canonicalize()?
            };
        let stamp = Stamp::capture(&program, cancel)?;
        let identity = cache::key("sox-rate-v", &(&stamp, cache::digest_file(&program, cancel)?))?;
        Ok(Self { program, stamp, identity })
    }
    pub fn convert(&self, store: &mut Store, id: &str, source: &PcmMeta, samples: &[f64],
        rate: u32, path: &Path, cancel: &CancellationToken, progress: &watch::Sender<Progress>) -> Result<PcmMeta> {
        check(cancel)?;
        progress.send_replace(Progress::Resampling { path: path.to_owned(), target_rate: rate });
        self.stamp.verify(&self.program, cancel)?;
        let channels = source.format.channels;
        let frames = samples.len() / channels;
        let expected = (frames as u128 * u128::from(rate) + u128::from(source.format.sample_rate) / 2) / u128::from(source.format.sample_rate);
        let bytes = u64::try_from((expected + 1) * channels as u128 * 8)?;
        let scratch = (samples.len() as u64).checked_mul(8).and_then(|n| n.checked_add(bytes.checked_mul(2)?)).context("SoX scratch size overflow")?;
        if bytes > store.options.max_source_bytes || scratch > store.remaining()? { bail!("SoX conversion exceeds private cache budget"); }
        // SoX's internal sample type is signed 32-bit. A power-of-two gain
        // maximizes usable resolution while retaining headroom for interpolation.
        let mut peak = 0.0_f64;
        for chunk in samples.chunks(65536) {
            check(cancel)?;
            for &x in chunk { peak = peak.max(x.abs()); }
        }
        let scale = if peak == 0.0 { 1.0 } else { 2.0_f64.powi(((peak * 4.0).log2().ceil() as i32).clamp(-100, 100)) };
        let mut input = store.temp()?;
        {
            let mut writer = BufWriter::with_capacity(256 * 1024, input.as_file_mut());
            for chunk in samples.chunks(65536) {
                check(cancel)?;
                for &x in chunk { writer.write_all(&(x / scale).to_le_bytes())?; }
            }
            writer.flush()?;
        }
        let output = store.temp()?;
        let stderr = store.temp()?;
        let mut child = Command::new(&self.program).args(["-D", "-V2", "-t", "f64", "-L", "-r"])
            .arg(source.format.sample_rate.to_string()).args(["-c", &channels.to_string()]).arg(input.path())
            .args(["-t", "f64", "-L", "-r"]).arg(rate.to_string()).args(["-c", &channels.to_string()]).arg(output.path())
            .args(["rate", "-v", &rate.to_string()]).stdin(Stdio::null()).stdout(Stdio::null())
            .stderr(Stdio::from(stderr.reopen()?)).spawn().context("start SoX rate converter")?;
        let status = loop {
            if cancel.is_cancelled() { let _ = child.kill(); let _ = child.wait(); check(cancel)?; }
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if output.as_file().metadata().map_or(true, |m| m.len() > bytes) {
                        let _ = child.kill(); let _ = child.wait(); bail!("SoX output exceeds expected extent");
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(e) => { let _ = child.kill(); let _ = child.wait(); return Err(e.into()); }
            }
        };
        let mut messages = String::new();
        File::open(stderr.path())?.take(64 * 1024).read_to_string(&mut messages)?;
        if !status.success() || messages.to_ascii_lowercase().contains("clip") { bail!("SoX conversion failed or clipped: {messages}"); }
        let len = output.as_file().metadata()?.len();
        let frame_bytes = channels as u64 * 8;
        if len == 0 || len % frame_bytes != 0 || (u128::from(len / frame_bytes)).abs_diff(expected) > 1 { bail!("unexpected SoX output extent"); }
        let mut canonical = store.temp()?;
        let digest = {
            let mut writer = PcmWriter::new(canonical.as_file_mut(), bytes);
            let mut reader = BufReader::new(File::open(output.path())?);
            let mut data = vec![0u8; 65536 * 8];
            let mut values = Vec::with_capacity(65536);
            let mut left = len;
            while left > 0 {
                check(cancel)?;
                let n = left.min(data.len() as u64) as usize;
                reader.read_exact(&mut data[..n])?;
                values.clear();
                for x in data[..n].chunks_exact(8) {
                    let v = f64::from_le_bytes(x.try_into()?) * scale;
                    if !v.is_finite() || v.abs() > 16.0 { bail!("converted PCM outside measurement domain"); }
                    values.push(v);
                }
                writer.push(&values)?;
                left -= n as u64;
            }
            writer.finish()?
        };
        let mut format = source.format.clone();
        format.sample_rate = rate; format.encoding = Encoding::Float;
        let meta = PcmMeta { format, frames: len / frame_bytes, digest };
        self.stamp.verify(&self.program, cancel)?;
        drop(input); drop(output); drop(stderr);
        let target = store.pcm(id);
        store.commit(canonical, &target, cancel)?;
        store.write("source", id, &meta, cancel)?;
        Ok(meta)
    }
}
