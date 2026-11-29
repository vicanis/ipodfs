use ipodfs::{import, prepare_device, Audio, Format};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

const DEVICE: &str = "test-shuffle";
const SD: &str = "iPod_Control/iTunes/iTunesSD";
const STATS: &str = "iPod_Control/iTunes/iTunesStats";
const OLD_PATHS: [&str; 2] = [
    "iPod_Control/Music/F00/OLD1.mp3",
    "iPod_Control/Music/F00/OLD2.mp3",
];

struct Fixture {
    temp: PathBuf,
    volume: PathBuf,
    storage: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let temp = std::env::temp_dir().join(format!(
            "ipodfs-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&temp).unwrap();
        let volume = temp.join("iPod");
        let storage = temp.join("local");
        let fixture = Self {
            temp,
            volume,
            storage,
        };
        fixture.write(&fixture.volume.join(OLD_PATHS[0]), b"one original song");
        fixture.write(&fixture.volume.join(OLD_PATHS[1]), b"another original song");
        fixture.write(&fixture.volume.join(SD), &original_sd());
        fixture.write(&fixture.volume.join(STATS), &original_stats());
        fixture.write(
            &fixture
                .volume
                .join("iPod_Control/Speakable/Tracks/0000000000001234.wav"),
            b"original announcement",
        );
        fixture.write(
            &fixture.volume.join("iPod_Control/iTunes/iTunesDB"),
            b"original host database",
        );
        fixture
    }

    fn write(&self, path: &Path, bytes: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn add(&self, relative: &str, data: &[u8]) -> PathBuf {
        let source = self.temp.join("source").join(relative);
        self.write(&source, data);
        source
    }

    fn run(&self, paths: &[PathBuf]) -> ipodfs::Report {
        import(
            &self.volume,
            &self.storage,
            DEVICE,
            paths,
            test_probe,
            |_, _, _| {},
        )
        .unwrap()
    }

    fn prepare(&self) -> std::io::Result<()> {
        prepare_device(&self.volume, &self.storage, DEVICE)
    }

    fn read(&self, relative: &str) -> Vec<u8> {
        fs::read(self.volume.join(relative)).unwrap()
    }

    fn journal(&self, name: &str) -> PathBuf {
        self.storage.join(DEVICE).join(name)
    }

    fn copied_tracks(&self) -> Vec<Vec<u8>> {
        let database = self.read(SD);
        let tracks = track_records(&database);
        tracks[2..]
            .iter()
            .map(|track| {
                let end = track[24..280].iter().position(|byte| *byte == 0).unwrap();
                let path = std::str::from_utf8(&track[25..24 + end]).unwrap();
                self.read(path)
            })
            .collect()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.temp);
    }
}

fn test_probe(path: &Path) -> Result<Audio, String> {
    match path.file_name().unwrap().to_str().unwrap() {
        "broken.mp3" => Err("повреждён".into()),
        _ if path.extension().is_some_and(|ext| ext == "mp3") => Ok(Audio {
            format: Format::Mp3,
            duration_ms: 2000,
        }),
        _ => Err("формат не поддерживается".into()),
    }
}

#[test]
fn starts_a_library_from_the_empty_index_written_by_apple() {
    let fixture = Fixture::new();
    // An actual A1373 with zero indexed tracks uses a 64-byte root and an
    // empty 68-byte playlist header. The track table is absent.
    let mut empty = vec![0; 132];
    empty[..4].copy_from_slice(b"bdhs");
    empty[64..68].copy_from_slice(b"hphs");
    empty[29] = 1;
    for (offset, value) in [(4, 0x02010001), (8, 64), (40, 64), (68, 68)] {
        write_word(&mut empty, offset, value);
    }
    for pos in [76, 84, 92, 100, 108] {
        write_word(&mut empty, pos, u32::MAX);
    }
    fs::write(fixture.volume.join(SD), &empty).unwrap();
    fs::remove_file(fixture.volume.join(STATS)).unwrap();
    fixture.prepare().unwrap();
    assert_eq!(fixture.read(SD), empty);

    assert_eq!(
        fixture
            .run(&[fixture.add("first.mp3", b"first track")])
            .added,
        1
    );
    fixture.prepare().unwrap();
    let sd = fixture.read(SD);
    assert_eq!(sd[29], 1);
    assert_eq!(track_records(&sd).len(), 1);
    let playlists = playlist_records(&sd);
    assert_eq!(playlists.len(), 1);
    assert_eq!(word(playlists[0], 24), 1);
    assert_eq!(word(playlists[0], 44), 0);
    assert_eq!(fixture.read(OLD_PATHS[0]), b"one original song");
}

#[test]
fn recursive_import_appends_in_order_and_preserves_existing_music_and_announcements() {
    let fixture = Fixture::new();
    fixture.add("album/disc 1/10.mp3", b"track ten");
    fixture.add("album/disc 1/2.mp3", b"track two");
    fixture.add("album/disc 2/1.mp3", b"track one on disc two");
    fixture.add("album/disc 2/original.mp3", b"one original song");
    fixture.add("album/disc 2/broken.mp3", b"bad mp3");
    fixture.add("album/cover.jpg", b"cover");
    let folder = fixture.temp.join("source/album");

    fixture.prepare().unwrap();
    let report = fixture.run(std::slice::from_ref(&folder));
    assert_eq!(report.added, 3);
    assert_eq!(report.skipped.len(), 3);
    assert_eq!(report.stopped, None);
    assert_eq!(
        fixture.copied_tracks(),
        vec![
            b"track two".to_vec(),
            b"track ten".to_vec(),
            b"track one on disc two".to_vec()
        ]
    );

    let before = original_sd();
    let after = fixture.read(SD);
    assert_eq!(&track_records(&after)[..2], &track_records(&before)[..]);
    assert_eq!(playlist_records(&after)[1], playlist_records(&before)[1]);
    let master = playlist_records(&after)[0];
    assert_eq!(
        master[44..]
            .chunks_exact(4)
            .map(|chunk| word(chunk, 0))
            .collect::<Vec<_>>(),
        vec![1, 0, 2, 3, 4]
    );
    assert_eq!(
        fixture.read("iPod_Control/Speakable/Tracks/0000000000001234.wav"),
        b"original announcement"
    );
    assert_eq!(
        fixture.read("iPod_Control/iTunes/iTunesDB"),
        b"original host database"
    );
    let stats = fixture.read(STATS);
    assert_eq!(word(&stats, 0), 5);
    assert_eq!(stats[4..72], original_stats()[4..]);
    let backup = fs::read_dir(fixture.journal("Backups"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert_eq!(fs::read(backup.join("iTunesSD")).unwrap(), before);

    let again = fixture.run(&[folder]);
    assert_eq!(again.added, 0);
    assert_eq!(again.skipped.len(), 6);
    assert_eq!(fixture.read(SD), after);
}

#[test]
fn a_copy_failure_preserves_committed_tracks_and_the_rest_of_the_import() {
    let fixture = Fixture::new();
    let first = fixture.add("one.mp3", b"first track");
    let missing = fixture.add("two.mp3", b"removed source");
    let last = fixture.add("three.mp3", b"last track");

    let report = import(
        &fixture.volume,
        &fixture.storage,
        DEVICE,
        &[first, missing.clone(), last],
        |source| {
            if source == missing {
                fs::remove_file(source).unwrap();
            }
            test_probe(source)
        },
        |_, _, _| {},
    )
    .unwrap();

    assert_eq!(report.added, 2);
    assert_eq!(report.skipped.len(), 1);
    assert_eq!(report.skipped[0].0, missing);
    assert_eq!(report.stopped, None);
    assert_eq!(
        fixture.copied_tracks(),
        vec![b"first track".to_vec(), b"last track".to_vec()]
    );
}

#[test]
fn reconnect_rolls_back_the_interrupted_track_and_keeps_the_previous_import() {
    let fixture = Fixture::new();
    let first = fixture.add("one.mp3", b"completed");
    let second = fixture.add("two.mp3", b"interrupted");
    assert_eq!(fixture.run(&[first]).added, 1);
    let before_sd = fixture.read(SD);
    let before_stats = fixture.read(STATS);

    assert_eq!(fixture.run(&[second]).added, 1);
    fs::rename(fixture.journal("finished"), fixture.journal("pending")).unwrap();
    // Simulate a disconnect after copying the music and publishing Stats,
    // before the final rename of iTunesSD.
    fs::write(fixture.volume.join(SD), &before_sd).unwrap();
    fixture.prepare().unwrap();
    assert_eq!(fixture.read(SD), before_sd);
    assert_eq!(fixture.read(STATS), before_stats);
    assert_eq!(fixture.copied_tracks(), vec![b"completed".to_vec()]);
    assert_eq!(
        fs::read_dir(fixture.volume.join("iPod_Control/Music/F00"))
            .unwrap()
            .count(),
        3
    );
}

#[test]
fn reconnect_keeps_the_committed_track_if_only_the_journal_cleanup_was_interrupted() {
    let fixture = Fixture::new();
    let source = fixture.add("one.mp3", b"committed");
    assert_eq!(fixture.run(&[source]).added, 1);
    fs::rename(fixture.journal("finished"), fixture.journal("pending")).unwrap();
    // Firmware can write play counts before macOS sees the volume again.
    let mut played = fixture.read(STATS);
    write_word(&mut played, 76, 1);
    fs::write(fixture.volume.join(STATS), &played).unwrap();
    fixture.prepare().unwrap();
    assert_eq!(fixture.copied_tracks(), vec![b"committed".to_vec()]);
    assert_eq!(fixture.read(STATS), played);
    assert!(!fixture.journal("pending").exists());
}

#[test]
fn unreadable_indexes_are_rejected_without_writing_to_the_ipod() {
    let fixture = Fixture::new();
    fs::write(fixture.volume.join(SD), b"bad").unwrap();
    let source = fixture.add("one.mp3", b"track");
    assert!(fixture.prepare().is_err());
    assert!(import(
        &fixture.volume,
        &fixture.storage,
        DEVICE,
        &[source],
        test_probe,
        |_, _, _| {}
    )
    .is_err());
    assert_eq!(fixture.read(SD), b"bad");
    assert!(!fixture.journal("Backups").exists());
}

fn word(bytes: &[u8], offset: usize) -> usize {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize
}

fn write_word(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn track_records(sd: &[u8]) -> Vec<&[u8]> {
    records(sd, word(sd, 36), 20)
}

fn playlist_records(sd: &[u8]) -> Vec<&[u8]> {
    records(sd, word(sd, 40), 68)
}

fn records(sd: &[u8], header: usize, prefix: usize) -> Vec<&[u8]> {
    (0..word(sd, header + 8))
        .map(|index| {
            let start = word(sd, header + prefix + index * 4);
            &sd[start..start + word(sd, start + 4)]
        })
        .collect()
}

fn original_sd() -> Vec<u8> {
    let mut sd = vec![0; 1012];
    for (offset, tag) in [
        (0, b"bdhs"),
        (64, b"hths"),
        (92, b"rths"),
        (464, b"rths"),
        (836, b"hphs"),
        (912, b"lphs"),
        (964, b"lphs"),
    ] {
        sd[offset..offset + 4].copy_from_slice(tag);
    }
    for (offset, value) in [
        (4, 0x02010001),
        (8, 64),
        (12, 2),
        (16, 2),
        (32, 2),
        (36, 64),
        (40, 836),
        (68, 28),
        (72, 2),
        (84, 92),
        (88, 464),
        (96, 372),
        (468, 372),
        (840, 76),
        (844, 2),
        (904, 912),
        (908, 964),
        (916, 52),
        (920, 2),
        (924, 2),
        (936, 1),
        (956, 1),
        (960, 0),
        (968, 48),
        (972, 1),
        (976, 1),
        (980, 0x1234),
        (988, 2),
        (1008, 1),
        (420, 0x1234),
        (792, 0x5678),
    ] {
        write_word(&mut sd, offset, value);
    }
    sd[29] = 1;
    for (offset, path) in [116, 488].into_iter().zip(OLD_PATHS) {
        let path = format!("/{path}");
        sd[offset..offset + path.len()].copy_from_slice(path.as_bytes());
    }
    sd
}

fn original_stats() -> Vec<u8> {
    let mut stats = vec![0; 72];
    for (offset, value) in [(0, 2), (8, 32), (12, 7), (40, 32), (44, 2)] {
        write_word(&mut stats, offset, value);
    }
    stats
}
