use crate::shuffle::Shuffle;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

const DATABASE_DIR: &str = "iPod_Control/iTunes";
const MUSIC_DIR: &str = "iPod_Control/Music/F00";
const SD: &str = "iTunesSD";
const STATS: &str = "iTunesStats";
const MAX_DATABASE: u64 = 32 * 1024 * 1024;

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub(crate) struct Volume {
    root: PathBuf,
    device: u64,
    inode: u64,
}

impl Volume {
    pub(crate) fn open(root: &Path) -> io::Result<Self> {
        let metadata = fs::symlink_metadata(root)?;
        if !metadata.is_dir() {
            return Err(invalid("том iPod недоступен"));
        }
        Ok(Self {
            root: root.to_owned(),
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    pub(crate) fn check(&self) -> io::Result<()> {
        let current = Self::open(&self.root)?;
        if current.device != self.device || current.inode != self.inode {
            return Err(invalid("том iPod сменился во время операции"));
        }
        Ok(())
    }

    pub(crate) fn path(&self, relative: &Path) -> io::Result<PathBuf> {
        self.check()?;
        let mut path = self.root.clone();
        for component in relative.components() {
            let std::path::Component::Normal(name) = component else {
                return Err(invalid("недопустимый путь на iPod"));
            };
            path.push(name);
            match fs::symlink_metadata(&path) {
                Ok(metadata)
                    if metadata.file_type().is_symlink() || metadata.dev() != self.device =>
                {
                    return Err(invalid("путь выходит за пределы тома iPod"));
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(path)
    }

    fn database_path(&self, name: &str) -> io::Result<PathBuf> {
        self.path(&Path::new(DATABASE_DIR).join(name))
    }

    pub(crate) fn databases(&self) -> io::Result<Databases> {
        let sd = read_optional(&self.database_path(SD)?)?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "на iPod отсутствует база iTunesSD")
        })?;
        let stats = read_optional(&self.database_path(STATS)?)?;
        Ok(Databases { sd, stats })
    }

    fn music_path(&self, name: &str) -> io::Result<PathBuf> {
        self.path(&Path::new(MUSIC_DIR).join(name))
    }
}

#[derive(PartialEq, Eq)]
pub(crate) struct Databases {
    pub(crate) sd: Vec<u8>,
    pub(crate) stats: Option<Vec<u8>>,
}

pub(crate) struct Journal {
    directory: PathBuf,
    _lock: File,
}

extern "C" {
    fn flock(fd: std::ffi::c_int, operation: std::ffi::c_int) -> std::ffi::c_int;
}

impl Journal {
    pub(crate) fn open(storage: &Path, identity: &str) -> io::Result<Self> {
        if identity.is_empty()
            || identity.len() > 128
            || !identity
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(invalid("не удалось определить идентификатор iPod"));
        }
        let directory = storage.join(identity);
        fs::create_dir_all(&directory)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(directory.join("lock"))?;
        // LOCK_EX | LOCK_NB on macOS and other BSD-compatible systems.
        if unsafe { flock(lock.as_raw_fd(), 2 | 4) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            directory,
            _lock: lock,
        })
    }

    pub(crate) fn backup(&self, databases: &Databases, batch_id: u64) -> io::Result<()> {
        let backups = self.directory.join("Backups");
        fs::create_dir_all(&backups)?;
        let backup = backups.join(format!("{batch_id:016X}"));
        fs::create_dir(&backup)?;
        databases.save(&backup)?;
        sync_directory(&backups)
    }

    pub(crate) fn import(
        &self,
        volume: &Volume,
        source: &Path,
        name: &str,
        size: u64,
        old: &Databases,
        new: &Databases,
    ) -> io::Result<()> {
        let pending = self.directory.join("pending");
        let staging = self.directory.join("staging");
        remove_directory(&staging)?;
        fs::create_dir(&staging)?;
        fs::create_dir(staging.join("old"))?;
        fs::create_dir(staging.join("new"))?;
        old.save(&staging.join("old"))?;
        new.save(&staging.join("new"))?;
        write_new(
            &staging.join("track"),
            format!("{name}\n{size}\n").as_bytes(),
        )?;
        sync_directory(&staging)?;
        fs::rename(&staging, &pending)?;
        sync_directory(&self.directory)?;

        let result = self.install(volume, source, name, size, old, new);
        match result {
            Ok(()) => self.finish(&pending),
            Err(error) => match self.recover(volume) {
                Ok(true) => Ok(()),
                Ok(false) => Err(error),
                Err(recovery) => Err(io::Error::new(
                    error.kind(),
                    format!(
                        "{error}. При повторном подключении потребуется восстановление: {recovery}"
                    ),
                )),
            },
        }
    }

    fn install(
        &self,
        volume: &Volume,
        source: &Path,
        name: &str,
        size: u64,
        old: &Databases,
        new: &Databases,
    ) -> io::Result<()> {
        if &volume.databases()? != old {
            return Err(invalid("база изменилась с момента начала импорта"));
        }
        let pending_sd = volume.database_path(&format!("{name}.sd"))?;
        let pending_stats = volume.database_path(&format!("{name}.stats"))?;
        let track = volume.music_path(name)?;
        let music = track.parent().unwrap();
        fs::create_dir_all(music)?;

        // Reserve space for the new indexes before writing the audio.
        write_new(&pending_sd, &new.sd)?;
        if let Some(stats) = &new.stats {
            write_new(&pending_stats, stats)?;
        }
        volume.check()?;
        let temporary_track = volume.music_path(&format!("{name}.part"))?;
        let mut input = File::open(source)?;
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary_track)?;
        if io::copy(&mut input, &mut output)? != size {
            return Err(invalid("размер исходного файла изменился во время импорта"));
        }
        output.sync_all()?;
        drop(output);
        volume.check()?;
        if track.exists() {
            return Err(invalid("имя файла на iPod уже занято"));
        }
        let publication = self.directory.join("pending/publish-track");
        write_new(&publication, b"")?;
        sync_directory(publication.parent().unwrap())?;
        volume.check()?;
        fs::rename(&temporary_track, &track)?;
        sync_directory(music)?;
        volume.check()?;
        if new.stats.is_some() {
            fs::rename(&pending_stats, volume.database_path(STATS)?)?;
        }
        // iTunesSD is published last. Recovery can recognize a completed commit.
        fs::rename(&pending_sd, volume.database_path(SD)?)?;
        sync_directory(pending_sd.parent().unwrap())?;
        volume.check()
    }

    pub(crate) fn has_pending(&self) -> io::Result<bool> {
        self.directory.join("pending").try_exists()
    }

    pub(crate) fn recover(&self, volume: &Volume) -> io::Result<bool> {
        let pending = self.directory.join("pending");
        if !pending.try_exists()? {
            return Ok(false);
        }
        let info = fs::read_to_string(pending.join("track"))?;
        let (name, size) = parse_track(&info)?;
        let old = Databases::load(&pending.join("old"))?;
        let new = Databases::load(&pending.join("new"))?;
        let sd_path = volume.database_path(SD)?;
        let stats_path = volume.database_path(STATS)?;
        let sd = read_optional(&sd_path)?;
        let stats = read_optional(&stats_path)?;
        if sd.as_ref().is_some_and(|value| {
            value != &old.sd && value != &new.sd && Shuffle::read(value, None).is_ok()
        }) {
            return Err(invalid(
                "база на iPod изменилась, резервная копия сохранена на Mac",
            ));
        }
        let track = volume.music_path(name)?;
        let temporary_track = volume.music_path(&format!("{name}.part"))?;
        let publication = pending.join("publish-track");
        let published = publication.try_exists()? && !temporary_track.try_exists()?;
        let committed = sd.as_ref() == Some(&new.sd)
            && compatible_stats(&new, stats.as_deref())
            && fs::metadata(&track).is_ok_and(|file| file.is_file() && file.len() == size);

        volume.check()?;
        remove_file(&volume.database_path(&format!("{name}.sd"))?)?;
        remove_file(&volume.database_path(&format!("{name}.stats"))?)?;
        if !committed {
            if sd.as_ref() != Some(&old.sd) {
                restore(volume, SD, name, Some(&old.sd))?;
            }
            if !compatible_stats(&old, stats.as_deref()) {
                restore(volume, STATS, name, old.stats.as_deref())?;
            }
            if published {
                remove_file(&track)?;
            }
            // Do not infer a successful rename after deleting its source.
            remove_file(&publication)?;
            sync_directory(&pending)?;
        }
        remove_file(&temporary_track)?;
        if let Some(music) = track.parent().filter(|path| path.is_dir()) {
            sync_directory(music)?;
        }
        sync_directory(sd_path.parent().unwrap())?;
        volume.check()?;
        self.finish(&pending)?;
        Ok(committed)
    }

    fn finish(&self, pending: &Path) -> io::Result<()> {
        let finished = self.directory.join("finished");
        remove_directory(&finished)?;
        fs::rename(pending, &finished)?;
        sync_directory(&self.directory)?;
        Ok(())
    }
}

impl Databases {
    fn save(&self, directory: &Path) -> io::Result<()> {
        write_new(&directory.join(SD), &self.sd)?;
        if let Some(stats) = &self.stats {
            write_new(&directory.join(STATS), stats)?;
        }
        sync_directory(directory)
    }

    fn load(directory: &Path) -> io::Result<Self> {
        Ok(Self {
            sd: read_optional(&directory.join(SD))?
                .ok_or_else(|| invalid("неполный журнал импорта"))?,
            stats: read_optional(&directory.join(STATS))?,
        })
    }
}

pub(crate) fn track_location(name: &str) -> String {
    format!("{MUSIC_DIR}/{name}")
}

fn parse_track(info: &str) -> io::Result<(&str, u64)> {
    let mut lines = info.lines();
    let name = lines.next().unwrap_or_default();
    let (stem, extension) = name
        .split_once('.')
        .ok_or_else(|| invalid("неполный журнал импорта"))?;
    let valid_id = stem.len() == 18
        && stem.starts_with("IP")
        && stem[2..].bytes().all(|b| b.is_ascii_hexdigit());
    let size = lines.next().and_then(|size| size.parse().ok());
    if !valid_id || !matches!(extension, "mp3" | "m4a" | "wav" | "aif") || lines.next().is_some() {
        return Err(invalid("недопустимая запись в журнале импорта"));
    }
    Ok((
        name,
        size.ok_or_else(|| invalid("неполный журнал импорта"))?,
    ))
}

fn compatible_stats(databases: &Databases, stats: Option<&[u8]>) -> bool {
    match (databases.stats.as_deref(), stats) {
        (None, None) => true,
        (Some(expected), Some(actual)) => {
            expected == actual || Shuffle::read(&databases.sd, Some(actual)).is_ok()
        }
        _ => false,
    }
}

fn restore(volume: &Volume, destination: &str, name: &str, data: Option<&[u8]>) -> io::Result<()> {
    let path = volume.database_path(destination)?;
    let Some(data) = data else {
        return remove_file(&path);
    };
    let temporary = volume.database_path(&format!("{name}.{destination}.restore"))?;
    remove_file(&temporary)?;
    write_new(&temporary, data)?;
    volume.check()?;
    fs::rename(temporary, path)
}

fn read_optional(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() && metadata.len() <= MAX_DATABASE => {
            fs::read(path).map(Some)
        }
        Ok(_) => Err(invalid("неверный размер базы iPod")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn write_new(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(data)?;
    file.sync_all()
}

fn remove_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn remove_directory(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn sync_directory(path: &Path) -> io::Result<()> {
    match File::open(path)?.sync_all() {
        // Some FAT drivers reject fsync on a directory descriptor.
        Err(error) if matches!(error.raw_os_error(), Some(22 | 45)) => Ok(()),
        result => result,
    }
}
