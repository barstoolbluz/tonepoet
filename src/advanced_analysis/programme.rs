//! Read-only album identity and CUE track extents. Pairing is by explicit
//! disc/track identity, never by coincidentally equal filename sort order.
use super::{cache::Stamp, check, Input};
use anyhow::{bail, Context, Result};
use std::{collections::{BTreeSet, HashSet}, fs, path::{Path, PathBuf}};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug)]
pub(super) struct TrackSpec {
    pub path: PathBuf,
    pub disc: u32,
    pub number: Option<u32>,
    pub start: u32,
    pub end: Option<u32>,
}
pub(super) struct Programme {
    pub album: bool,
    pub tracks: Vec<TrackSpec>,
    pub cues: Vec<(PathBuf, Stamp)>,
    pub scope: Vec<PathBuf>,
}
fn ext(path: &Path) -> String { path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase() }
fn pcm_path(path: &Path) -> Result<PathBuf> {
    let path = path.canonicalize().with_context(|| format!("resolve {}", path.display()))?;
    if !path.is_file() || matches!(ext(&path).as_str(), "dsf" | "dff" | "iso") { bail!("not a supported PCM source: {}", path.display()); }
    // WavPack can carry DSD without a distinct file extension. Reject the
    // DSD block flag rather than letting FFmpeg's DSD-to-PCM path run.
    if ext(&path) == "wv" {
        use std::io::Read;
        let mut header = [0u8; 32];
        fs::File::open(&path)?.read_exact(&mut header)?;
        if &header[..4] == b"wvpk" && u32::from_le_bytes(header[24..28].try_into()?) & 0x8000_0000 != 0 {
            bail!("DSD WavPack source is outside round 3");
        }
    }
    Ok(path)
}
fn number_from_name(path: &Path) -> Option<u32> {
    let name = path.file_stem()?.to_str()?;
    let n = name.bytes().take_while(u8::is_ascii_digit).count();
    if n == 0 || name.as_bytes().get(n).is_some_and(|c| !matches!(*c, b' ' | b'-' | b'_' | b'.')) { return None; }
    name[..n].parse::<u32>().ok().filter(|n| *n > 0)
}
fn file_track(path: &Path, read_tags: bool) -> Result<TrackSpec> {
    use lofty::{file::TaggedFileExt, tag::Accessor};
    let path = pcm_path(path)?;
    let mut disc = crate::tui::probe::extract_disc_from_path(&path);
    let mut number = number_from_name(&path);
    if read_tags {
        if let Ok(tags) = lofty::read_from_path(&path) {
            if let Some(tag) = tags.primary_tag().or_else(|| tags.first_tag()) {
                disc = tag.disk().filter(|n| *n > 0).unwrap_or(disc);
                number = tag.track().filter(|n| *n > 0).or(number);
            }
        }
    }
    Ok(TrackSpec { path, disc, number, start: 0, end: None })
}
fn cue(path: &Path, cancel: &CancellationToken) -> Result<Programme> {
    let path = path.canonicalize()?;
    let parent = path.parent().context("CUE has no parent")?.to_owned();
    let stamp = Stamp::capture(&path, cancel)?;
    let sheet = crate::convert::cue_parser::parse_cue_file(&path).map_err(anyhow::Error::msg)?;
    let mut tracks: Vec<TrackSpec> = Vec::new();
    let mut numbers = HashSet::new();
    let mut closed = HashSet::new();
    for t in sheet.tracks {
        check(cancel)?;
        let name = t.file.context("CUE track lacks FILE")?.replace('\\', "/");
        let source = pcm_path(&parent.join(name))?;
        if !source.starts_with(&parent) { bail!("CUE carrier outside selected album directory"); }
        let start = t.index01_frames.context("CUE track lacks INDEX 01")?;
        if t.number == 0 || !numbers.insert(t.number) { bail!("duplicate or zero CUE track number"); }
        if let Some(previous) = tracks.last_mut() {
            if previous.path == source {
                if start <= previous.start { bail!("non-increasing CUE INDEX 01"); }
                previous.end = Some(start);
            } else { closed.insert(previous.path.clone()); }
        }
        if closed.contains(&source) { bail!("CUE carrier reappears after another carrier"); }
        tracks.push(TrackSpec { path: source, disc: crate::tui::probe::extract_disc_from_path(&path), number: Some(t.number), start, end: None });
    }
    if tracks.is_empty() { bail!("empty CUE programme"); }
    stamp.verify(&path, cancel)?;
    Ok(Programme { album: true, tracks, cues: vec![(path, stamp)], scope: vec![parent] })
}

pub(super) fn resolve(input: &Input, cancel: &CancellationToken) -> Result<Programme> {
    check(cancel)?;
    let (paths, album, scope) = match input {
        Input::File(path) => {
            let track = file_track(path, false)?;
            let scope = vec![track.path.parent().context("source has no parent")?.to_owned()];
            return Ok(Programme { album: false, tracks: vec![track], cues: vec![], scope });
        }
        Input::Cue(path) => return cue(path, cancel),
        Input::AlbumFiles(paths) => (paths.clone(), true, Vec::new()),
        Input::AlbumDirectory(dir) => {
            let dir = dir.canonicalize()?;
            let mut files = Vec::new(); let mut cues = Vec::new();
            for entry in fs::read_dir(&dir)? {
                check(cancel)?;
                let p = entry?.path();
                if !p.is_file() || p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.')) { continue; }
                if ext(&p) == "cue" { cues.push(p); }
                else if crate::convert::classify::is_audio_file_path(&p) { files.push(p); }
            }
            if cues.len() > 1 { bail!("multiple CUE sheets; select the intended CUE explicitly"); }
            if let Some(c) = cues.first() {
                let resolved = cue(c, cancel)?;
                let carriers: BTreeSet<_> = resolved.tracks.iter().map(|t| t.path.clone()).collect();
                let found = files.iter().map(|p| p.canonicalize()).collect::<std::io::Result<BTreeSet<_>>>()?;
                if found != carriers { bail!("CUE and directory membership differ; select explicit CUE or album files"); }
                return Ok(resolved);
            }
            (files, true, vec![dir])
        }
    };
    let mut tracks = Vec::new(); let mut seen = HashSet::new();
    for p in paths {
        check(cancel)?;
        let track = file_track(&p, true)?;
        if !seen.insert(track.path.clone()) { bail!("duplicate physical album member"); }
        tracks.push(track);
    }
    if tracks.is_empty() { bail!("empty PCM album"); }
    tracks.sort_by(|a,b| (a.disc, a.number.unwrap_or(u32::MAX), &a.path).cmp(&(b.disc, b.number.unwrap_or(u32::MAX), &b.path)));
    Ok(Programme { album, tracks, cues: vec![], scope })
}

/// Validate the prospective root before creating it, even if it does not yet
/// exist. Explicitly selected parent directories are read-only scopes too.
pub(super) fn private_root(root: &Path, programmes: &[&Programme]) -> Result<PathBuf> {
    let absolute = if root.is_absolute() { root.to_owned() } else { std::env::current_dir()?.join(root) };
    if absolute.components().any(|c| matches!(c, std::path::Component::ParentDir)) { bail!("cache path must not contain parent-directory components"); }
    let mut parent = absolute.as_path();
    let mut tail = Vec::new();
    while !parent.exists() {
        tail.push(parent.file_name().context("invalid cache path")?.to_owned());
        parent = parent.parent().context("cache path has no existing ancestor")?;
    }
    let mut canonical = parent.canonicalize()?;
    for part in tail.into_iter().rev() { canonical.push(part); }
    for programme in programmes {
        for scope in programme.scope.iter().map(PathBuf::as_path).chain(programme.tracks.iter().filter_map(|t| t.path.parent())) {
            if canonical.starts_with(scope) { bail!("advanced analysis cache must be outside the measured library scope"); }
        }
    }
    Ok(canonical)
}
