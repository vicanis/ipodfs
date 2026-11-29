//! The fourth-generation firmware reads iTunesSD and positional iTunesStats.
use std::io;
use std::path::{Component, Path, PathBuf};

type Bytes = Vec<u8>;
const TRACK_PATH: std::ops::Range<usize> = 24..280;
const MAX_TRACKS: usize = 50_000;

fn malformed() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "неизвестный или повреждённый формат базы Shuffle",
    )
}

fn number(bytes: &[u8], offset: usize) -> io::Result<usize> {
    let field = bytes
        .get(offset..)
        .and_then(|tail| tail.get(..4))
        .ok_or_else(malformed)?;
    Ok(u32::from_le_bytes(field.try_into().unwrap()) as usize)
}

fn set(bytes: &mut [u8], offset: usize, value: usize) -> io::Result<()> {
    let value = u32::try_from(value).map_err(|_| malformed())?;
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    Ok(())
}

fn chunk<'a>(bytes: &'a [u8], offset: usize, tag: &[u8; 4], min: usize) -> io::Result<&'a [u8]> {
    let tail = bytes.get(offset..).ok_or_else(malformed)?;
    let length = number(tail, 4)?;
    if !tail.starts_with(tag) || length < min {
        return Err(malformed());
    }
    tail.get(..length).ok_or_else(malformed)
}

fn section(
    bytes: &[u8],
    offset: usize,
    header_tag: &[u8; 4],
    record_tag: &[u8; 4],
    record_min: usize,
    end: usize,
) -> io::Result<(Bytes, Vec<Bytes>)> {
    let header = chunk(bytes, offset, header_tag, 20)?;
    let count = number(header, 8)?;
    let prefix_size = header
        .len()
        .checked_sub(count * 4)
        .filter(|n| *n >= 20)
        .ok_or_else(malformed)?;
    if count > MAX_TRACKS || offset + header.len() > end {
        return Err(malformed());
    }

    let mut records = Vec::with_capacity(count);
    let mut next = offset + header.len();
    for index in 0..count {
        let start = number(header, prefix_size + index * 4)?;
        let record = chunk(bytes, start, record_tag, record_min)?;
        if start != next || start + record.len() > end {
            return Err(malformed());
        }
        next += record.len();
        records.push(record.to_vec());
    }
    if next != end {
        return Err(malformed());
    }
    Ok((header[..prefix_size].to_vec(), records))
}

pub(crate) struct Shuffle {
    root: Bytes,
    track_header: Bytes,
    tracks: Vec<Bytes>,
    playlist_header: Bytes,
    playlists: Vec<Bytes>,
    master: usize,
    stats: Option<Bytes>,
}

impl Shuffle {
    pub(crate) fn read(sd: &[u8], stats: Option<&[u8]>) -> io::Result<Self> {
        let root_len = number(sd, 8)?;
        let playlist_offset = number(sd, 40)?;
        if !sd.starts_with(b"bdhs") || root_len != 64 {
            return Err(malformed());
        }
        let track_offset = number(sd, 36)?;
        // Apple writes no track header or master playlist when the library is empty.
        let empty = track_offset == 0
            && playlist_offset == root_len
            && number(sd, 12)? == 0
            && number(sd, 16)? == 0;
        let (track_header, tracks) = if empty {
            let mut header = vec![0; 20];
            header[..4].copy_from_slice(b"hths");
            (header, Vec::new())
        } else if track_offset == root_len {
            section(sd, track_offset, b"hths", b"rths", 340, playlist_offset)?
        } else {
            return Err(malformed());
        };
        let (mut playlist_header, mut playlists) =
            section(sd, playlist_offset, b"hphs", b"lphs", 44, sd.len())?;
        if number(sd, 12)? != tracks.len()
            || number(sd, 16)? != playlists.len()
            || number(sd, 32)? > tracks.len()
        {
            return Err(malformed());
        }

        let mut master = None;
        for (index, playlist) in playlists.iter().enumerate() {
            let count = number(playlist, 8)?;
            if count != (playlist.len() - 44) / 4
                || (playlist.len() - 44) % 4 != 0
                || number(playlist, 12)? > count
            {
                return Err(malformed());
            }
            for position in 0..count {
                if number(playlist, 44 + position * 4)? >= tracks.len() {
                    return Err(malformed());
                }
            }
            if number(playlist, 24)? == 1 && master.replace(index).is_some() {
                return Err(malformed());
            }
        }

        let mut root = sd[..root_len].to_vec();
        if empty {
            let mut playlist = vec![0; 44];
            playlist[..4].copy_from_slice(b"lphs");
            set(&mut playlist, 4, 44)?;
            set(&mut playlist, 24, 1)?;
            set(&mut root, 16, 1)?;
            set(&mut root, 36, root_len)?;
            if playlist_header.len() >= 68 {
                set(&mut playlist_header, 12, 1)?;
            } else {
                playlist_header[14..16].copy_from_slice(&1_u16.to_le_bytes());
            }
            playlists.push(playlist);
            master = Some(0);
        }
        let stats = stats
            .map(|stats| validate_stats(stats, tracks.len()))
            .transpose()?;
        Ok(Self {
            root,
            track_header,
            tracks,
            playlist_header,
            playlists,
            master: master.ok_or_else(malformed)?,
            stats,
        })
    }

    pub(crate) fn paths(&self) -> io::Result<Vec<PathBuf>> {
        self.tracks
            .iter()
            .map(|track| {
                let field = &track[TRACK_PATH];
                let end = field
                    .iter()
                    .position(|byte| *byte == 0)
                    .ok_or_else(malformed)?;
                let name = std::str::from_utf8(&field[..end]).map_err(|_| malformed())?;
                let name = name.replace(':', "/");
                let relative = Path::new(name.strip_prefix('/').unwrap_or(&name));
                if relative.as_os_str().is_empty()
                    || relative
                        .components()
                        .any(|component| !matches!(component, Component::Normal(_)))
                {
                    return Err(malformed());
                }
                Ok(relative.to_path_buf())
            })
            .collect()
    }

    pub(crate) fn append(
        &mut self,
        relative: &str,
        id: u64,
        format: u32,
        duration_ms: u32,
    ) -> io::Result<()> {
        let path = format!("/{relative}");
        if path.len() >= TRACK_PATH.len() || self.tracks.len() >= MAX_TRACKS {
            return Err(malformed());
        }
        if self
            .tracks
            .iter()
            .any(|track| track[328..336] == id.to_le_bytes())
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "повтор идентификатора трека",
            ));
        }
        let mut record = vec![0; 372];
        record[..4].copy_from_slice(b"rths");
        set(&mut record, 4, 372)?;
        set(&mut record, 12, duration_ms as usize)?;
        set(&mut record, 20, format as usize)?;
        record[24..24 + path.len()].copy_from_slice(path.as_bytes());
        record[284] = 1; // Include in shuffle playback.
        set(&mut record, 288, 0x200)?;
        set(&mut record, 292, 0x200)?;
        record[316] = 1;
        record[328..336].copy_from_slice(&id.to_le_bytes());

        let playlist = &mut self.playlists[self.master];
        let length = playlist.len() + 4;
        let music_count = number(&self.root, 32)? + 1;
        let playlist_music = number(playlist, 12)? + 1;
        set(playlist, 4, length)?;
        set(playlist, 8, (length - 44) / 4)?;
        set(playlist, 12, playlist_music)?;
        playlist.extend_from_slice(&(self.tracks.len() as u32).to_le_bytes());
        if let Some(stats) = &mut self.stats {
            let offset = stats.len();
            stats.resize(offset + 32, 0);
            set(stats, offset, 32)?;
            set(stats, 0, self.tracks.len() + 1)?;
        }
        self.tracks.push(record);
        set(&mut self.root, 12, self.tracks.len())?;
        set(&mut self.root, 32, music_count)?;
        Ok(())
    }

    pub(crate) fn encode(mut self) -> io::Result<(Bytes, Option<Bytes>)> {
        write_section(&mut self.root, self.track_header, self.tracks)?;
        let offset = self.root.len();
        set(&mut self.root, 40, offset)?;
        write_section(&mut self.root, self.playlist_header, self.playlists)?;
        Ok((self.root, self.stats))
    }
}

fn write_section(output: &mut Bytes, mut header: Bytes, records: Vec<Bytes>) -> io::Result<()> {
    let slots = output.len() + header.len();
    let length = header.len() + records.len() * 4;
    set(&mut header, 4, length)?;
    set(&mut header, 8, records.len())?;
    output.extend(header);
    output.resize(slots + records.len() * 4, 0);
    for (index, record) in records.into_iter().enumerate() {
        let offset = output.len();
        set(output, slots + index * 4, offset)?;
        output.extend(record);
    }
    Ok(())
}

fn validate_stats(stats: &[u8], tracks: usize) -> io::Result<Bytes> {
    if stats.len() < 8 || number(stats, 0)? != tracks {
        return Err(malformed());
    }
    let mut offset = 8;
    for _ in 0..tracks {
        let length = number(stats, offset)?;
        if length < 32 || length > stats.len() - offset {
            return Err(malformed());
        }
        offset += length;
    }
    if offset != stats.len() {
        return Err(malformed());
    }
    Ok(stats.to_vec())
}
