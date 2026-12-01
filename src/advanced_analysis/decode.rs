//! One physical decode. Preserve the integer lattice and the actual frame clock.
use super::{cache::{self, PcmMeta, PcmWriter, Stamp, Store}, check, Encoding, Format, Progress};
use crate::convert::replaygain::{frame_to_interleaved_f64, ordered_roles_from_layout};
use crate::flac_envelope::WrappedFlacDecodeGuard;
use anyhow::{bail, Context, Result};
use ffmpeg_next as ffmpeg;
use std::path::Path;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

pub(super) fn source_id(stamp: &Stamp) -> Result<String> {
    // The linked decoder and demuxer versions are part of cache identity.
    cache::key("physical-linear-lattice-v2", &(stamp, unsafe { ffmpeg::ffi::avcodec_version() }, unsafe { ffmpeg::ffi::avformat_version() }))
}

pub(super) fn decode(path: &Path, stamp: &Stamp, store: &mut Store, id: &str,
    cancel: &CancellationToken, progress: &watch::Sender<Progress>) -> Result<PcmMeta> {
    use ffmpeg::util::format::sample::Sample;
    check(cancel)?;
    progress.send_replace(Progress::Decoding { path: path.to_owned(), frames: 0 });
    crate::tui::probe::ensure_ffmpeg_init_pub();
    let guard = WrappedFlacDecodeGuard::for_path(path, true)?;
    let mut input = ffmpeg::format::input(path).with_context(|| format!("open {}", path.display()))?;
    let stream = input.streams().best(ffmpeg::media::Type::Audio)
        .ok_or_else(|| anyhow::anyhow!("no audio stream: {}", path.display()))?;
    let index = stream.index();
    let params = stream.parameters();
    let codec = format!("{:?}", params.id()).to_ascii_uppercase();
    if codec.starts_with("DSD") || codec.starts_with("DST") { bail!("DSD sources are outside Advanced Analysis round 3"); }
    // Coded bit width is not a linear PCM lattice (notably A-law and mu-law).
    // Trust valid bits only for codecs that preserve linear integer samples.
    // Otherwise infer the decoded grid without claiming a source declaration.
    let linear = matches!(codec.as_str(),
        "PCM_U8" | "PCM_S8" | "PCM_S8_PLANAR" |
        "PCM_U16LE" | "PCM_U16BE" | "PCM_S16LE" | "PCM_S16BE" |
        "PCM_S16LE_PLANAR" | "PCM_S16BE_PLANAR" |
        "PCM_U24LE" | "PCM_U24BE" | "PCM_S24LE" | "PCM_S24BE" | "PCM_S24LE_PLANAR" |
        "PCM_U32LE" | "PCM_U32BE" | "PCM_S32LE" | "PCM_S32BE" | "PCM_S32LE_PLANAR" |
        "PCM_S64LE" | "PCM_S64BE" | "PCM_DVD" | "PCM_BLURAY");
    let lossless = matches!(codec.as_str(), "FLAC" | "ALAC" | "WAVPACK" | "TTA" | "APE" |
        "TAK" | "SHORTEN" | "MLP" | "TRUEHD");
    // SAFETY: the parameters object owns or borrows valid FFmpeg parameters.
    let declared = unsafe { let p = &*params.as_ptr();
        if (linear || lossless) && p.bits_per_raw_sample > 0 { p.bits_per_raw_sample }
        else if linear { p.bits_per_coded_sample } else { 0 }
    };
    let mut decoder = ffmpeg::codec::context::Context::from_parameters(params)?.decoder().audio()?;
    let mut temp = store.temp()?;
    let limit = store.remaining()?.min(store.options.max_source_bytes);
    let mut writer = PcmWriter::new(temp.as_file_mut(), limit);
    let mut format: Option<Format> = None;
    let mut layout = None;
    let mut sample_format = None;
    let mut frames = 0_u64;
    let mut frame = ffmpeg::util::frame::Audio::empty();
    // A drain is called after each accepted packet and at clean EOF. No second
    // decode, no resampler, no inferred sample count from container duration.
    let mut drain = |decoder: &mut ffmpeg::decoder::Audio, flushing: bool, frames: &mut u64| -> Result<bool> {
        loop {
            check(cancel)?;
            match decoder.receive_frame(&mut frame) {
                Ok(()) => {
                    let channels = usize::from(frame.channels());
                    let rate = frame.rate();
                    if !(1..=64).contains(&channels) || !(8000..=768000).contains(&rate) {
                        bail!("unsupported decoded PCM geometry ({rate} Hz, {channels} channels)");
                    }
                    let width = match frame.format() {
                        Sample::U8(_) => Some(8), Sample::I16(_) => Some(16), Sample::I32(_) => Some(32),
                        Sample::F32(_) | Sample::F64(_) => None,
                        Sample::I64(_) => bail!("64-bit integer PCM has no exact supported audioscopy lattice"),
                        _ => bail!("unsupported decoded sample representation"),
                    };
                    let encoding = match width {
                        Some(w) if declared > 0 && declared <= i32::from(w) => Encoding::Integer(declared as u8),
                        Some(w) if linear => Encoding::Integer(w),
                        _ => Encoding::Float,
                    };
                    let next = Format { sample_rate: rate, channels, encoding,
                        loudness_roles: ordered_roles_from_layout(frame.channel_layout(), channels).ok() };
                    if let Some(previous) = &format {
                        if *previous != next || layout != Some(frame.channel_layout()) || sample_format != Some(frame.format()) {
                            bail!("decoder changed PCM representation or channel layout mid-source");
                        }
                    } else {
                        layout = Some(frame.channel_layout());
                        sample_format = Some(frame.format());
                        format = Some(next);
                    }
                    let samples = frame_to_interleaved_f64(&frame, channels)?;
                    if samples.len() != frame.samples().checked_mul(channels).context("decoded frame size overflow")? {
                        bail!("decoder returned an inconsistent PCM extent");
                    }
                    let integer_scale = match encoding {
                        Encoding::Integer(bits) => Some(2.0_f64.powi(i32::from(bits) - 1)),
                        Encoding::Float => None,
                    };
                    for &v in &samples {
                        if !v.is_finite() || v.abs() > 16.0 { bail!("decoded sample outside audioscopy's numerical domain"); }
                        if let Some(scale) = integer_scale {
                            let code = v * scale;
                            if code.fract() != 0.0 || code < -scale || code >= scale {
                                bail!("decoded integer PCM contradicts declared lattice");
                            }
                        }
                    }
                    let next_frames = guard.checked_advance(*frames, frame.samples() as u64).map_err(|e| anyhow::anyhow!("{e}"))?;
                    writer.push(&samples)?;
                    *frames = next_frames;
                    progress.send_replace(Progress::Decoding { path: path.to_owned(), frames: *frames });
                }
                Err(ffmpeg::Error::Eof) => return Ok(true),
                Err(ffmpeg::Error::Other { errno }) if errno == ffmpeg::util::error::EAGAIN => {
                    if flushing { bail!("decoder flush did not reach EOF"); }
                    return Ok(false);
                }
                Err(_) if guard.accepts_post_extent_error(*frames) => return Ok(true),
                Err(e) => return Err(e.into()),
            }
        }
    };
    let mut ended = false;
    loop {
        check(cancel)?;
        let mut packet = ffmpeg::Packet::empty();
        match packet.read(&mut input) {
            Ok(()) => {}, Err(ffmpeg::Error::Eof) => break,
            Err(_) if guard.accepts_post_extent_error(frames) => { ended = true; break; },
            Err(e) => return Err(e.into()),
        }
        if packet.stream() != index { continue; }
        if let Err(e) = decoder.send_packet(&packet) {
            if guard.accepts_post_extent_error(frames) { ended = true; break; }
            return Err(e.into());
        }
        if drain(&mut decoder, false, &mut frames)? {
            // EOF before demux EOF is only acceptable for the verified wrapper.
            if !guard.accepts_post_extent_error(frames) { bail!("premature audio decoder EOF"); }
            ended = true; break;
        }
    }
    if !ended {
        match decoder.send_eof() {
            Ok(()) => { drain(&mut decoder, true, &mut frames)?; },
            Err(_) if guard.accepts_post_extent_error(frames) => {},
            Err(e) => return Err(e.into()),
        }
    }
    drop(drain);
    guard.validate_complete(frames).map_err(|e| anyhow::anyhow!("{e}"))?;
    let meta = PcmMeta { format: format.context("no decoded audio frames")?, frames, digest: writer.finish()? };
    if !meta.valid(store.options.max_source_bytes) { bail!("invalid decoded PCM extent"); }
    stamp.verify(path, cancel)?;
    let target = store.pcm(id);
    store.commit(temp, &target, cancel)?;
    store.write("source", id, &meta, cancel)?;
    Ok(meta)
}
