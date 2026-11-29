mod shuffle;
mod transaction;

use shuffle::Shuffle;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};
use transaction::{track_location, Databases, Journal, Volume};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Mp3,
    M4a,
    Wav,
    Aiff,
}

impl Format {
    fn extension(self) -> &'static str {
        match self {
            Self::Mp3 => "mp3",
            Self::M4a => "m4a",
            Self::Wav => "wav",
            Self::Aiff => "aif",
        }
    }

    fn firmware_type(self) -> u32 {
        match self {
            Self::Mp3 | Self::Aiff => 1,
            Self::M4a => 2,
            Self::Wav => 4,
        }
    }
}

pub struct Audio {
    pub format: Format,
    pub duration_ms: u32,
}

#[derive(Default, Debug)]
pub struct Report {
    pub added: usize,
    pub skipped: Vec<(PathBuf, String)>,
    pub stopped: Option<String>,
}

pub fn prepare_device(root: &Path, storage: &Path, identity: &str) -> io::Result<()> {
    let volume = Volume::open(root)?;
    Journal::open(storage, identity)?.recover(&volume)?;
    let databases = volume.databases()?;
    Shuffle::read(&databases.sd, databases.stats.as_deref())?.paths()?;
    Ok(())
}

pub fn import(
    root: &Path,
    storage: &Path,
    identity: &str,
    inputs: &[PathBuf],
    probe: impl Fn(&Path) -> Result<Audio, String>,
    progress: impl Fn(usize, usize, &Path),
) -> io::Result<Report> {
    let volume = Volume::open(root)?;
    let journal = Journal::open(storage, identity)?;
    journal.recover(&volume)?;
    let mut databases = volume.databases()?;
    let mut tracks = index_tracks(&volume, &databases)?;
    let mut report = Report::default();
    let files = collect_files(inputs, &mut report);
    let total = files.len();
    let mut backed_up = false;

    for (index, source) in files.into_iter().enumerate() {
        progress(index + 1, total, &source);
        if let Err(error) = volume.check() {
            report.stopped = Some(error.to_string());
            break;
        }

        let size = match fs::metadata(&source) {
            Ok(info) => info.len(),
            Err(error) => {
                report.skipped.push((source, error.to_string()));
                continue;
            }
        };
        match duplicate(
            &source,
            tracks.get(&size).map(Vec::as_slice).unwrap_or_default(),
        ) {
            Ok(true) => {
                report.skipped.push((source, "уже есть на iPod".into()));
                continue;
            }
            Ok(false) => {}
            Err(error) => {
                report.skipped.push((source, error.to_string()));
                continue;
            }
        }
        let audio = match probe(&source) {
            Ok(audio) => audio,
            Err(reason) => {
                report.skipped.push((source, reason));
                continue;
            }
        };

        let id = unique_id()?;
        let name = format!("IP{id:016X}.{}", audio.format.extension());
        let relative = track_location(&name);
        let target = volume.path(Path::new(&relative))?;
        if target.try_exists()? {
            report
                .skipped
                .push((source, "имя на iPod уже занято".into()));
            continue;
        }
        let mut next = Shuffle::read(&databases.sd, databases.stats.as_deref())?;
        next.append(
            &relative,
            id,
            audio.format.firmware_type(),
            audio.duration_ms,
        )?;
        let (sd, stats) = next.encode()?;
        let next = Databases { sd, stats };

        if !backed_up {
            journal.backup(&databases, id)?;
            backed_up = true;
        }
        match journal.import(&volume, &source, &name, size, &databases, &next) {
            Ok(()) => {
                report.added += 1;
                tracks.entry(size).or_default().push(target);
                databases = next;
            }
            Err(error) => {
                if journal.has_pending()? || volume.check().is_err() {
                    report.stopped = Some(error.to_string());
                    break;
                }
                let reason = if error.raw_os_error() == Some(28) {
                    "недостаточно места на iPod".into()
                } else {
                    error.to_string()
                };
                report.skipped.push((source, reason));
            }
        }
    }
    Ok(report)
}

fn unique_id() -> io::Result<u64> {
    let mut bytes = [0; 8];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes).max(1))
}

fn index_tracks(volume: &Volume, databases: &Databases) -> io::Result<HashMap<u64, Vec<PathBuf>>> {
    let mut index = HashMap::<_, Vec<_>>::new();
    for relative in Shuffle::read(&databases.sd, databases.stats.as_deref())?.paths()? {
        let path = volume.path(&relative)?;
        match fs::metadata(&path) {
            Ok(info) if info.is_file() => index.entry(info.len()).or_default().push(path),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(index)
}

fn duplicate(source: &Path, candidates: &[PathBuf]) -> io::Result<bool> {
    for candidate in candidates {
        let mut input = BufReader::new(File::open(source)?);
        let mut existing = BufReader::new(File::open(candidate)?);
        if equal(&mut input, &mut existing)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn equal(left: &mut impl io::BufRead, right: &mut impl io::BufRead) -> io::Result<bool> {
    loop {
        let a = left.fill_buf()?;
        let b = right.fill_buf()?;
        let length = a.len().min(b.len());
        if length == 0 {
            return Ok(a.is_empty() && b.is_empty());
        }
        if a[..length] != b[..length] {
            return Ok(false);
        }
        left.consume(length);
        right.consume(length);
    }
}

fn collect_files(inputs: &[PathBuf], report: &mut Report) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for input in inputs {
        let start = files.len();
        let mut pending = vec![input.clone()];
        while let Some(path) = pending.pop() {
            let kind = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata.file_type(),
                Err(error) => {
                    report.skipped.push((path, error.to_string()));
                    continue;
                }
            };
            if kind.is_file() {
                files.push(path);
            } else if kind.is_dir() {
                match fs::read_dir(&path) {
                    Ok(entries) => {
                        for entry in entries {
                            match entry {
                                Ok(entry)
                                    if entry.file_name() != ".DS_Store"
                                        && !entry
                                            .file_name()
                                            .to_string_lossy()
                                            .starts_with("._") =>
                                {
                                    pending.push(entry.path())
                                }
                                Ok(_) => {}
                                Err(error) => {
                                    report.skipped.push((path.clone(), error.to_string()))
                                }
                            }
                        }
                    }
                    Err(error) => report.skipped.push((path, error.to_string())),
                }
            } else {
                report
                    .skipped
                    .push((path, "пропущена ссылка или специальный файл".into()));
            }
        }
        files[start..].sort_by(|a, b| natural(&a.to_string_lossy(), &b.to_string_lossy()));
    }
    files
}

fn natural(left: &str, right: &str) -> Ordering {
    let (folded_left, folded_right) = (left.to_lowercase(), right.to_lowercase());
    let (mut a, mut b) = (folded_left.as_bytes(), folded_right.as_bytes());
    while let (Some(&x), Some(&y)) = (a.first(), b.first()) {
        if x.is_ascii_digit() && y.is_ascii_digit() {
            let ax = a.iter().take_while(|byte| byte.is_ascii_digit()).count();
            let by = b.iter().take_while(|byte| byte.is_ascii_digit()).count();
            let av = &a[a[..ax].iter().take_while(|byte| **byte == b'0').count()..ax];
            let bv = &b[b[..by].iter().take_while(|byte| **byte == b'0').count()..by];
            let order = av.len().cmp(&bv.len()).then_with(|| av.cmp(bv));
            if order != Ordering::Equal {
                return order;
            }
            a = &a[ax..];
            b = &b[by..];
        } else {
            match x.cmp(&y) {
                Ordering::Equal => {
                    a = &a[1..];
                    b = &b[1..];
                }
                order => return order,
            }
        }
    }
    a.len().cmp(&b.len()).then_with(|| left.cmp(right))
}

#[cfg(target_os = "macos")]
mod ffi;
