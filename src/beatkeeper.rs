use crate::config::Config;
use crate::log::ScopedLogger;
use crate::memory::MemReader;
use crate::memory::MemoryReadErrorType;
use crate::memory::MemoryReadError;
use crate::outputmodules::ModuleDefinition;
use crate::outputmodules::OutputModule;
use crate::utils::PhraseParser;
use crate::RekordboxOffsets;
use crate::memory::PointerChainValue;
use binrw::BinRead;
use notify::Watcher;
use rekordcrate::anlz::{self, BeatGrid};
use std::io::Cursor;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use crate::playhead::Playhead;
use crate::rbversion::Detected;
use std::collections::HashMap;

use crate::memory::Value;








pub struct Rekordbox {
    masterdeck_index: Value<u8>,
    current_bpms: Vec<Value<f32>>,
    sample_positions: Vec<Value<i64>>,
    track_infos: Vec<PointerChainValue<[u8; 200]>>,
    anlz_paths: Vec<PointerChainValue<[u8; 500]>>,
    track_uuids: Vec<Option<PointerChainValue<[u8; 64]>>>,
    deckcount: usize,
    phraseparser: PhraseParser,
    mem: MemReader
}

impl Rekordbox {
    fn new(offsets: RekordboxOffsets, decks: usize) -> Result<Self, MemoryReadError> {
        let mem = crate::memory::MemReader::new()?;

        let current_bpms = mem.new_values(&offsets.current_bpm[0..decks])?;
        let sample_positions = mem.new_values(&offsets.sample_position[0..decks])?;
        let track_infos = mem.new_pointerchain_values(&offsets.track_info[0..decks]);
        let anlz_paths = mem.new_pointerchain_values(&offsets.anlz_path[0..decks]);
        let track_uuids = offsets.track_uuid[0..decks]
            .iter()
            .map(|p| p.clone().map(|p| mem.new_pointerchain_value(p)))
            .collect();

        let deckcount = current_bpms.len();

        let masterdeck_index_val: Value<u8> = mem.new_value(&offsets.masterdeck_index)?;

        Ok(Self {
            current_bpms,
            sample_positions,
            masterdeck_index: masterdeck_index_val,
            deckcount,
            track_infos,
            anlz_paths,
            track_uuids,
            phraseparser: PhraseParser::new(),
            mem
        })
    }

    fn read_timing_data(&self, deck: usize) -> Result<TimingDataRaw, MemoryReadError> {
        let sample_position = self.sample_positions[deck].read(&self.mem)?;
        let current_bpm = self.current_bpms[deck].read(&self.mem)?;

        Ok(TimingDataRaw {
            current_bpm,
            sample_position,
        })
    }

    /// Follow the BPM, position and master deck pointer chains again. If we
    /// connected while Rekordbox was still starting, the cached addresses can
    /// point at a startup object that stays readable but never changes.
    /// Returns a description of every address that moved.
    fn refresh_addresses(&self) -> Vec<String> {
        let mut moved = vec![];
        let mut note = |name: String, r: Option<(usize, usize)>| {
            if let Some((old, new)) = r {
                moved.push(format!("{name}: {old:X} -> {new:X}"));
            }
        };
        note("master deck index".to_string(), self.masterdeck_index.refresh(&self.mem));
        for i in 0..self.deckcount {
            note(format!("deck {} BPM", i + 1), self.current_bpms[i].refresh(&self.mem));
            note(format!("deck {} position", i + 1), self.sample_positions[i].refresh(&self.mem));
        }
        moved
    }

    fn read_masterdeck_index(&self) -> Result<usize, MemoryReadError> {
        Ok(self.masterdeck_index.read(&self.mem)? as usize)
    }

    fn get_track_infos(&self) -> Result<Vec<TrackInfo>, MemoryReadError> {
        (0..self.deckcount)
            .map(|i| {
                let raw = self.track_infos[i]
                    .read(&self.mem)?
                    .into_iter()
                    .take_while(|x| *x != 0x00)
                    .collect::<Vec<u8>>();
                let text = String::from_utf8(raw).unwrap_or_else(|_| "ERR".to_string());
                let mut lines = text
                    .lines()
                    .map(|x| x.split_once(": ").unwrap_or(("", "")).1)
                    .map(|x| x.to_string());

                Ok(TrackInfo {
                    title: lines.next().unwrap_or("".to_string()),
                    artist: lines.next().unwrap_or("".to_string()),
                    album: lines.next().unwrap_or("".to_string()),
                })
            })
            .collect()
    }

    fn get_anlz_paths(&self) -> Result<Vec<String>, MemoryReadError> {
        (0..self.deckcount)
            .map(|i| {
                let raw = self.anlz_paths[i]
                    .read(&self.mem)?
                    .into_iter()
                    .take_while(|x| *x != 0x00)
                    .collect::<Vec<u8>>();
                let path = String::from_utf8(raw).unwrap_or_else(|_| "ERR".to_string());
                if path.is_empty() {
                    return Ok(self.anlz_path_from_uuid(i).unwrap_or_default());
                }
                Ok(path)
            })
            .collect()
    }

    /// Tracks that Rekordbox analyses while loading them never get an ANLZ path
    /// on the deck, but the deck still knows the track's UUID, and the analysis
    /// is stored under USBANLZ/<first 3 chars>/<rest>/. Returns None until the
    /// file exists, so the path shows up (and is read) once analysis is done.
    fn anlz_path_from_uuid(&self, deck: usize) -> Option<String> {
        let raw = self.track_uuids.get(deck)?.as_ref()?.read(&self.mem).ok()?;
        let uuid = String::from_utf8(raw.into_iter().take_while(|x| *x != 0).collect()).ok()?;
        let valid = uuid.len() == 36
            && uuid.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
        if !valid {
            return None;
        }
        let path = format!("{}/PIONEER/USBANLZ/{}/{}/ANLZ0000.DAT", share_dir()?, &uuid[..3], &uuid[3..]);
        std::path::Path::new(&path).exists().then_some(path)
    }
}

/// Rekordbox's "share" folder, with forward slashes like the paths Rekordbox stores.
fn share_dir() -> Option<String> {
    #[cfg(target_os = "windows")]
    let dir = format!("{}/Pioneer/rekordbox/share", std::env::var("APPDATA").ok()?);
    #[cfg(target_os = "macos")]
    let dir = format!("{}/Library/Pioneer/rekordbox/share", std::env::var("HOME").ok()?);
    Some(dir.replace('\\', "/"))
}

#[derive(Debug)]
struct TimingDataRaw {
    current_bpm: f32,
    sample_position: i64,
}

#[derive(Debug, PartialEq, Clone)]
pub struct TrackInfo {
    pub title: String,
    pub artist: String,
    pub album: String,
}
impl Default for TrackInfo {
    fn default() -> Self {
        Self {
            title: "".to_string(),
            artist: "".to_string(),
            album: "".to_string(),
        }
    }
}

#[derive(Clone)]
struct ChangeTrackedValue<T> {
    value: T,
}
impl<T: std::cmp::PartialEq> ChangeTrackedValue<T> {
    fn new(value: T) -> Self {
        Self { value }
    }
    fn set(&mut self, value: T) -> bool {
        if self.value != value {
            self.value = value;
            true
        } else {
            false
        }
    }
}

/// A deck counts as playing while its position has changed this recently.
const PLAYING_HOLD: Duration = Duration::from_millis(300);

pub struct BeatKeeper {
    masterdeck_index: ChangeTrackedValue<usize>,
    last_positions: Vec<Option<i64>>,
    last_moved: Vec<Option<std::time::Instant>>,
    offset_samples: i64,
    running_modules: Vec<Box<dyn OutputModule>>,

    track_infos: Vec<ChangeTrackedValue<TrackInfo>>,
    track_trackers: Vec<TrackTracker>,

    anlz_paths: Vec<ChangeTrackedValue<String>>,
    // Size and modified time of each deck's DAT and EXT files when last read.
    // Rekordbox can create the DAT while it is still analysing and rewrite it a
    // few seconds later, and the watcher doesn't always report that, so the slow
    // update also re-reads the files when these change.
    anlz_stamps: Vec<AnlzStamp>,
    watcher: notify::RecommendedWatcher,
    watcher_rx: mpsc::Receiver<notify::Result<notify::Event>>,

    logger: ScopedLogger,
    last_error: Option<MemoryReadError>,
    keep_warm: bool,
    decks: usize,


    td_trackers: Vec<TrackingDataTracker>,
    master_td_tracker: TrackingDataTracker,

    // Beat prediction (keeper.predict_beats): the master deck's playhead,
    // extrapolated between Rekordbox's position updates. See playhead.rs.
    predict: bool,
    playhead: Playhead,
    last_stats_log: Instant,
}

type FileStamp = Option<(u64, std::time::SystemTime)>;

#[derive(Clone, Default, PartialEq)]
struct AnlzStamp {
    dat: FileStamp,
    ext: FileStamp,
}

impl AnlzStamp {
    fn of(dat_path: &str) -> Self {
        if dat_path.is_empty() {
            return Self::default();
        }
        let stamp = |p: &str| -> FileStamp {
            let m = std::fs::metadata(p).ok()?;
            Some((m.len(), m.modified().ok()?))
        };
        Self {
            dat: stamp(dat_path),
            ext: stamp(&dat_path.replace(".DAT", ".EXT")),
        }
    }
}

struct TrackingDataTracker {
    bpm_changed: ChangeTrackedValue<f32>,
    original_bpm_changed: ChangeTrackedValue<f32>,
    beat_changed: ChangeTrackedValue<f32>,
    pos_changed: ChangeTrackedValue<i64>,
    phrase: ChangeTrackedValue<String>,
    next_phrase: ChangeTrackedValue<String>,
    next_phrase_in: ChangeTrackedValue<i32>,
}

impl TrackingDataTracker {
    fn new() -> Self {
        Self {
            bpm_changed: ChangeTrackedValue::new(0.),
            original_bpm_changed: ChangeTrackedValue::new(0.),
            beat_changed: ChangeTrackedValue::new(0.),
            pos_changed: ChangeTrackedValue::new(0),
            phrase: ChangeTrackedValue::new("".to_string()),
            next_phrase: ChangeTrackedValue::new("".to_string()),
            next_phrase_in: ChangeTrackedValue::new(0),
        }
    }
}

impl BeatKeeper {
    pub fn start(
        offsets: HashMap<String, RekordboxOffsets>,
        versions: Vec<String>,
        fixed_version: Option<String>,
        modules: Vec<ModuleDefinition>,
        config: Config,
        logger: ScopedLogger,
    ) {
        let keeper_config = config.reduce_to_namespace("keeper");
        let update_rate = keeper_config.get_or_default("update_rate", 50);
        let slow_update_denominator = keeper_config.get_or_default("slow_update_every_nth", 50);

        let mut running_modules = vec![];

        logger.info("Active modules:");
        for module in modules {
            if !config.get_or_default(&format!("{}.enabled", module.config_name), false) {
                continue;
            }
            logger.info(&format!(" - {}", module.pretty_name));

            let conf = config.reduce_to_namespace(&module.config_name);
            match (module.create)(conf, ScopedLogger::new(&logger.logger, &module.pretty_name)) {
                Ok(module) => {
                    running_modules.push(module);
                }
                Err(()) => {
                    logger.err(&format!("Failed to start module {}", module.pretty_name));
                }
            }
        }

        let (watcher_tx, watcher_rx) = mpsc::channel();
        let watcher = match notify::recommended_watcher(watcher_tx){
            Ok(w) => w,
            Err(e) => {
                logger.err(&format!("Failed to create watcher: {e}"));
                return;
            }
        };

        let mut keeper = BeatKeeper {
            masterdeck_index: ChangeTrackedValue::new(0),
            last_positions: vec![None; 4],
            last_moved: vec![None; 4],
            offset_samples: (keeper_config.get_or_default("delay_compensation", 0.) * 44100. / 1000.) as i64,
            track_infos: vec![ChangeTrackedValue::new(Default::default()); 4],
            running_modules,
            logger: logger.clone(),
            last_error: None,
            track_trackers: (0..4).map(|_| TrackTracker::new()).collect(),
            keep_warm: keeper_config.get_or_default("keep_warm", true),
            decks: keeper_config.get_or_default("decks", 4),
            td_trackers: (0..4).map(|_| TrackingDataTracker::new()).collect(),
            master_td_tracker: TrackingDataTracker::new(),
            anlz_paths: vec![ChangeTrackedValue::new("".to_string()); 4],
            anlz_stamps: vec![AnlzStamp::default(); 4],
            watcher,
            watcher_rx,
            predict: keeper_config.get_or_default("predict_beats", false),
            playhead: Playhead::new(),
            last_stats_log: Instant::now(),
        };

        let mut rekordbox = None;

        let period = Duration::from_micros(1000000 / update_rate); // 50Hz
        let mut n = 0;

        let predict_tick = Duration::from_secs_f64(
            keeper_config.get_or_default("predict_tick_ms", 1.0f64).max(0.1) / 1000.,
        );
        for module in &mut keeper.running_modules {
            module.set_beat_prediction(keeper.predict);
        }
        if keeper.predict {
            logger.info(&format!(
                "Beat prediction on, checking every {:.1} ms",
                predict_tick.as_secs_f64() * 1000.
            ));
        }

        logger.info("Looking for Rekordbox...");
        println!();

        // last "can't connect yet" note, so each is logged once
        let mut last_note = String::new();
        fn note(logger: &ScopedLogger, last_note: &mut String, msg: String, error: bool) {
            if msg != *last_note {
                if error { logger.err(&msg) } else { logger.warn(&msg) }
                *last_note = msg;
            }
        }

        loop {
            if let Some(rb) = &rekordbox {
                let update_start_time = std::time::Instant::now();
                if let Err(e) = keeper.update(rb, n == 0) {
                    keeper.report_error(e);

                    rekordbox = None;
                    logger.err("Connection to Rekordbox lost");
                    logger.info("Reconnecting in 3s...");
                    thread::sleep(Duration::from_secs(3));
                } else {
                    n = (n + 1) % slow_update_denominator;
                    if keeper.predict {
                        // Between memory reads, send beats from the predicted
                        // playhead every predict_tick.
                        let next_update = update_start_time + period;
                        loop {
                            let now = Instant::now();
                            keeper.predict_tick(now);
                            if now >= next_update {
                                break;
                            }
                            thread::sleep(predict_tick.min(next_update - now));
                        }
                    } else {
                        let elapsed = update_start_time.elapsed();
                        if period > elapsed {
                            thread::sleep(period - elapsed);
                        }
                    }
                }
            } else {
                let detected = crate::rbversion::running_version();
                let version = match (&fixed_version, detected) {
                    (_, Detected::NotRunning) => {
                        note(&logger, &mut last_note, "Rekordbox is not running".to_string(), true);
                        thread::sleep(Duration::from_secs(3));
                        continue;
                    }
                    (Some(fixed), Detected::Version(v)) => {
                        if &v != fixed {
                            note(&logger, &mut last_note, format!(
                                "Rekordbox {v} is running, but keeper.rekordbox_version is {fixed}. Using {fixed}; set it to auto to follow Rekordbox"
                            ), false);
                        }
                        fixed.clone()
                    }
                    (Some(fixed), Detected::Unknown(_)) => fixed.clone(),
                    (None, Detected::Version(v)) => {
                        if !offsets.contains_key(&v) {
                            note(&logger, &mut last_note, format!(
                                "Rekordbox {v} is running, but there are no offsets for it. Available: {versions:?}"
                            ), true);
                            thread::sleep(Duration::from_secs(3));
                            continue;
                        }
                        v
                    }
                    (None, Detected::Unknown(path)) => {
                        let path = path.map(|p| format!(" ({})", p.display())).unwrap_or_default();
                        note(&logger, &mut last_note, format!(
                            "Couldn't read the version of the running Rekordbox{path}. Set keeper.rekordbox_version in the config"
                        ), true);
                        thread::sleep(Duration::from_secs(3));
                        continue;
                    }
                };
                match Rekordbox::new(offsets[&version].clone(), config.get_or_default("keeper.decks", 2)) {
                    Ok(rb) => {
                        rekordbox = Some(rb);
                        println!();
                        logger.good(&format!("Connected to Rekordbox {version}!"));
                        keeper.last_error = None;
                        last_note.clear();
                    }
                    Err(e) => {
                        keeper.report_error(e);
                        logger.info("...");
                        thread::sleep(Duration::from_secs(3));
                    }
                }
            }
        }
    }

    

    fn update(
        &mut self,
        rb: &Rekordbox,
        slow_update: bool,
    ) -> Result<(), MemoryReadError> {
        if slow_update {
            let moved = rb.refresh_addresses();
            if !moved.is_empty() {
                for m in &moved {
                    self.logger.info(&format!("Re-resolved {m}"));
                }
                self.playhead.reset();
            }
        }

        // let masterdeck_index_changed = self.masterdeck_index.set(td.masterdeck_index as usize);
        let rb_master = rb.read_masterdeck_index()?;
        if rb_master >= rb.deckcount {
            return Ok(()); // No master deck selected - rekordbox is not initialised
        }
        let master = self.choose_master(rb, rb_master);
        let masterdeck_index_changed = self.masterdeck_index.set(master);
        if masterdeck_index_changed {
            self.playhead.reset();
            if master == rb_master {
                self.logger.info(&format!("Following master deck {}", master + 1));
            } else {
                self.logger.info(&format!(
                    "Master deck {} is stopped, following playing deck {}",
                    rb_master + 1,
                    master + 1
                ));
            }
        }

        // let mut tracker_data = None;

        for module in &mut self.running_modules {
            module.pre_update();
        }

        for (i, (tracker, td_tracker)) in (self.track_trackers[0..self.decks])
            .iter_mut()
            .zip(self.td_trackers[0..self.decks].iter_mut())
            .enumerate()
        {
            let is_master = i == self.masterdeck_index.value;
            if is_master | self.keep_warm {
                let res =
                    tracker.update(rb, self.offset_samples, i);
                let Ok(res) = res else {
                    continue;
                };

                if is_master && self.predict {
                    let track = (res.timing_data_raw.sample_position + self.offset_samples) as f64 / 44100.;
                    // original_bpm is a placeholder 120 until the grid is loaded
                    // (the first update reads the position before the grid).
                    let rate_hint = if tracker.beatgrid.is_some() {
                        res.timing_data_raw.current_bpm as f64 / res.original_bpm as f64
                    } else {
                        1.0
                    };
                    self.playhead.observe(Instant::now(), track, rate_hint);
                }

                let bpm_changed = td_tracker.bpm_changed.set(res.timing_data_raw.current_bpm);
                let original_bpm_changed = td_tracker.original_bpm_changed.set(res.original_bpm);
                let beat_changed = td_tracker.beat_changed.set(res.beat);
                let pos_changed = td_tracker.pos_changed.set(res.timing_data_raw.sample_position);
                let phrase_changed = td_tracker.phrase.set(res.phrase.clone());
                let next_phrase_changed = td_tracker.next_phrase.set(res.next_phrase.clone());
                let next_phrase_in_changed = td_tracker.next_phrase_in.set(res.next_phrase_in);

                for module in &mut self.running_modules {
                    if beat_changed {
                        module.beat_update(res.beat, i);
                    }
                    if pos_changed {
                        module.time_update(res.timing_data_raw.sample_position as f32 / 44100., i);
                    }
                    if bpm_changed {
                        module.bpm_changed(res.timing_data_raw.current_bpm, i);
                    }
                    if original_bpm_changed {
                        module.original_bpm_changed(res.original_bpm, i);
                    }
                    if phrase_changed {
                        module.phrase_changed(&res.phrase, i);
                    }
                    if next_phrase_changed {
                        module.next_phrase_changed(&res.next_phrase, i);
                    }
                    if next_phrase_in_changed {
                        module.next_phrase_in(res.next_phrase_in, i);
                    }
                }

                if is_master {
                    let bpm_changed = self
                        .master_td_tracker
                        .bpm_changed
                        .set(res.timing_data_raw.current_bpm);
                    let original_bpm_changed = self
                        .master_td_tracker
                        .original_bpm_changed
                        .set(res.original_bpm);
                    let beat_changed = self.master_td_tracker.beat_changed.set(res.beat);
                    let pos_changed = self
                        .master_td_tracker
                        .pos_changed
                        .set(res.timing_data_raw.sample_position);
                    let phrase_changed = self
                        .master_td_tracker
                        .phrase
                        .set(res.phrase);
                    let next_phrase_changed = self
                        .master_td_tracker
                        .next_phrase
                        .set(res.next_phrase);
                    let next_phrase_in_changed = self
                        .master_td_tracker
                        .next_phrase_in
                        .set(res.next_phrase_in);


                    for module in &mut self.running_modules {
                        if beat_changed {
                            module.beat_update_master(res.beat);
                        }
                        if pos_changed {
                            module.time_update_master(
                                res.timing_data_raw.sample_position as f32 / 44100.,
                            );
                        }
                        if bpm_changed {
                            module.bpm_changed_master(res.timing_data_raw.current_bpm);
                        }
                        if original_bpm_changed {
                            module.original_bpm_changed_master(res.original_bpm);
                        }
                        if phrase_changed {
                            module.phrase_changed_master(&self.master_td_tracker.phrase.value);
                        }
                        if next_phrase_changed {
                            module.next_phrase_changed_master(&self.master_td_tracker.next_phrase.value);
                        }
                        if next_phrase_in_changed {
                            module.next_phrase_in_master(res.next_phrase_in);
                        }
                    }
                }
            }
        }


        let mut masterdeck_track_changed = false;

        if slow_update {
            for (i, track) in rb.get_track_infos()?.into_iter().enumerate() {
                if self.track_infos[i].set(track) {
                    for module in &mut self.running_modules {
                        module.track_changed(&self.track_infos[i].value, i);
                    }
                    self.track_trackers[i].track_changed = true;
                    masterdeck_track_changed |= self.masterdeck_index.value == i;
                }
            }


            let mut anlz_file_updates = [false; 4];
            while let Ok(u) = self.watcher_rx.try_recv(){
                match u {
                    Ok(event) => {
                        if let Some(path) = event.paths.first() {
                            let path = path.to_string_lossy().replace("\\", "/");
                            if let Some(i) = self.anlz_paths.iter().position(|x| x.value == path || x.value.replace(".DAT", ".EXT") == path) {
                                anlz_file_updates[i] = true;
                            }
                        }
                    }
                    Err(e) => {
                        self.logger.err(&format!("Watcher error: {e}"));
                    }
                }
            }

            for (i, path) in rb.get_anlz_paths()?.into_iter().enumerate() {
                let stamp = AnlzStamp::of(&path);
                if self.anlz_paths[i].value == path && self.anlz_stamps[i] != stamp && !anlz_file_updates[i] {
                    self.logger.debug(&format!("Deck {i} ANLZ files changed on disk, reloading"));
                    anlz_file_updates[i] = true;
                }
                self.anlz_stamps[i] = stamp;
                if self.anlz_paths[i].value != path || anlz_file_updates[i] {
                    if self.anlz_paths[i].value != path {
                        self.logger.debug(&format!("Deck {i} ANLZ file path changed: {path}"));

                        // Only unwatch if there was a previous path (not empty)
                        if !self.anlz_paths[i].value.is_empty() {
                            self.watcher.unwatch(std::path::Path::new(&self.anlz_paths[i].value)).unwrap_or_else(|e| {
                                self.logger.err(&format!("Deck {i}: Failed to unwatch path {}: {}", &self.anlz_paths[i].value, e));
                            });
                            self.watcher.unwatch(std::path::Path::new(&self.anlz_paths[i].value.replace(".DAT", ".EXT"))).unwrap_or_else(|e| {
                                self.logger.err(&format!("Deck {i}: Failed to unwatch path {}: {}", &self.anlz_paths[i].value.replace(".DAT", ".EXT"), e));
                            });
                        }

                        self.anlz_paths[i].set(path);

                        // Only watch if the new path is not empty
                        if !self.anlz_paths[i].value.is_empty() {
                            if let Err(e) = self.watcher.watch(std::path::Path::new(&self.anlz_paths[i].value), notify::RecursiveMode::NonRecursive) {
                                self.logger.err(&format!("Deck {i}: Failed to watch path {}: {}", &self.anlz_paths[i].value, e));
                            }
                            if let Err(e) = self.watcher.watch(std::path::Path::new(&self.anlz_paths[i].value.replace(".DAT", ".EXT")), notify::RecursiveMode::NonRecursive) {
                                self.logger.err(&format!("Deck {i}: Failed to watch path {}: {}", &self.anlz_paths[i].value.replace(".DAT", ".EXT"), e));
                            }
                        }
                    }

                    // Drop the old track's grid first. If the new one can't be read,
                    // sending nothing beats sending pulses at the wrong tempo and phase.
                    self.track_trackers[i].beatgrid = None;
                    self.track_trackers[i].songstructure = None;
                    if self.anlz_paths[i].value.is_empty() {
                        continue; // deck empty, or the ANLZ chain doesn't point at this deck's track
                    }

                    // TODO watch out here, there's probably loads of things that can go wrong
                    let Ok(bytes) = std::fs::read(&self.anlz_paths[i].value) else {
                        self.logger.err(&format!("Failed to read anlz file for deck {i}: {}", &self.anlz_paths[i].value));
                        self.logger.err("If you are loading a new streaming track for the first time, eject and load it again.");
                        continue;
                    };
                    let mut reader = Cursor::new(bytes);
                    let anlz = match rekordcrate::anlz::ANLZ::read(&mut reader){
                        Ok(a) => a,
                        Err(e) => {
                            self.logger.err(&format!("Failed to parse DAT file for song {}, path {}: {e}", &self.track_infos[i].value.title, &self.anlz_paths[i].value));
                            continue;
                        }
                    };
                    for section in anlz.sections {
                        #[allow(clippy::single_match)]
                        match section.content {
                            anlz::Content::BeatGrid(grid) => {
                                self.track_trackers[i].beatgrid = Some(grid);
                            }
                            _ => (),
                        }
                    }

                    let bytes = match std::fs::read(self.anlz_paths[i].value.replace(".DAT", ".EXT")) {
                        Ok(b) => b,
                        Err(e) => {
                            self.logger.err(&format!("Failed to read EXT file for song {}, path {}: {e}", &self.track_infos[i].value.title, &self.anlz_paths[i].value));
                            continue;
                        }
                    };

                    let mut reader = Cursor::new(bytes);
                    let anlz = match rekordcrate::anlz::ANLZ::read(&mut reader) {
                        Ok(a) => a,
                        Err(e) => {
                            self.logger.err(&format!("Failed to parse EXT file for song {}, path {}: {e}", &self.track_infos[i].value.title, &self.anlz_paths[i].value.replace(".DAT", ".EXT")));
                            continue;
                        }
                    };
                    for section in anlz.sections {
                        #[allow(clippy::single_match)]
                        match section.content {
                            anlz::Content::SongStructure(phrases) => {
                                self.track_trackers[i].songstructure = Some(phrases.data);
                            }
                            _ => (),
                        }
                    }
                }
            }
            for module in &mut self.running_modules {
                module.slow_update();
            }
        }

        if masterdeck_index_changed || masterdeck_track_changed {
            let track = &self.track_infos[self.masterdeck_index.value].value;
            self.logger
                .debug(&format!("Master track changed: {track:?}"));
            for module in &mut self.running_modules {
                module.track_changed_master(track);
            }
        }

        Ok(())
    }

    /// Rekordbox keeps MASTER on a deck after it stops, so follow a playing
    /// deck instead while the master deck is stopped. When the master deck is
    /// playing it always wins, so a deck that's only being cued in is ignored.
    fn choose_master(&mut self, rb: &Rekordbox, rb_master: usize) -> usize {
        let now = std::time::Instant::now();
        for i in 0..rb.deckcount {
            let Ok(td) = rb.read_timing_data(i) else { continue };
            if self.last_positions[i].is_some_and(|p| p != td.sample_position) {
                self.last_moved[i] = Some(now);
            }
            self.last_positions[i] = Some(td.sample_position);
        }
        let playing = |i: usize| self.last_moved[i].is_some_and(|t| now - t < PLAYING_HOLD);

        let previous = self.masterdeck_index.value;
        if playing(rb_master) {
            rb_master
        } else if previous < rb.deckcount && playing(previous) {
            previous
        } else {
            (0..rb.deckcount).find(|&i| playing(i)).unwrap_or(rb_master)
        }
    }

    /// Sends the master deck's predicted beat to the modules. Nothing while the
    /// deck is stopped or has no grid.
    fn predict_tick(&mut self, now: Instant) {
        if now.duration_since(self.last_stats_log) >= Duration::from_secs(10) {
            let s = self.playhead.stats;
            if s.count > 0 || s.snaps > 0 {
                self.logger.debug(&format!(
                    "Prediction: {} updates, error rms {:.2} ms, max {:.2} ms, {} snaps ({} jumps, biggest {:+.1} ms), speed {:.4}",
                    s.count,
                    s.rms_ms(),
                    s.max_abs * 1000.,
                    s.snaps,
                    s.jumps,
                    s.biggest_jump * 1000.,
                    self.playhead.rate()
                ));
            }
            self.playhead.stats = Default::default();
            self.last_stats_log = now;
        }

        let Some(track) = self.playhead.predict(now) else {
            return;
        };
        let Some(beat) = self.track_trackers[self.masterdeck_index.value].beat_at(track) else {
            return;
        };
        for module in &mut self.running_modules {
            module.beat_predicted_master(beat as f32);
        }
    }

    fn report_error(&mut self, e: MemoryReadError) {
        if let Some(last) = &self.last_error {
            if e == *last {
                return;
            }
        }
        let detail = if let Some(d) = &e.detail{
            &format!(": {d}")
        }else{
            ""
        };
        match e.error_type {
            MemoryReadErrorType::ProcessNotFound => {
                self.logger.err("Rekordbox process not found!");
            }
            MemoryReadErrorType::SnapshotFailed => {
                self.logger.err(&format!("Snapshot failed{detail}"));
                self.logger.info("    Ensure Rekordbox is running!");
            }
            MemoryReadErrorType::ReadMemoryFailed => {
                self.logger.err(&format!("Read memory failed{detail}"));
                self.logger.info("    Try the following:");
                self.logger.info("    - Wait for Rekordbox to start and load a track");
                self.logger.info("    - Ensure you have selected the correct Rekordbox version in the config");
                self.logger.info("    - Check the number of decks in the config");
                self.logger.info("    - Update the offsets and program");
                // self.logger.info("    - NOTE: Memory offsets from Windows may not work on macOS");
                self.logger.info("    If nothing works, wait for an update, or enable Debug in config and submit this entire error message on an Issue on GitHub.");
            }
            MemoryReadErrorType::WriteMemoryFailed => {
                // Should not happen as no memory is ever written
                self.logger.err(&format!("Write memory failed{detail}"));
                self.logger.err("This error should never happen - if it does, something is wrong");
            }
            MemoryReadErrorType::ModuleNotFound => {
                self.logger.err(&format!("Module not found: {detail}"));
                self.logger.err("This new exciting error has never been seen before! Please report this on GitHub!");
            }
        };
        if let Some(p) = &e.pointer {
            self.logger.debug(&format!("Pointer: {p}"));
        }
        if e.address != 0 {
            self.logger.debug(&format!("Address: {:X}", e.address));
        }
        self.last_error = Some(e);
    }
}

/// Beat in the bar (0..4) at `track_time` seconds.
///
/// Unlike `TrackTracker::update`, this interpolates between a grid beat and the
/// next one instead of extrapolating with the tempo. Grid times are whole
/// milliseconds, so at 175 BPM a grid beat is 343 ms after the previous one
/// while the tempo says 342.857: extrapolating crosses the next beat 0.14 ms
/// early, then drops back when the next grid beat takes over, and crosses it
/// again. With a predict tick right after a memory read (tens of microseconds
/// apart) that fired a trigger twice. Interpolating reaches each grid beat
/// exactly at its time, so the beat only goes up. It also uses binary search
/// and f64, as it runs every predict tick (f32 seconds are only good to
/// ~0.5 ms an hour into a track).
fn beat_in_grid(beats: &[anlz::Beat], track_time: f64) -> Option<f64> {
    if beats.is_empty() {
        return None;
    }
    let idx = beats
        .partition_point(|b| (b.time as f64 / 1000.) < track_time)
        .saturating_sub(1);
    let gridbeat = &beats[idx];
    let start = gridbeat.time as f64 / 1000.;
    let len = match beats.get(idx + 1) {
        Some(next) if next.time > gridbeat.time => (next.time - gridbeat.time) as f64 / 1000.,
        _ => 60. / (gridbeat.tempo.max(1) as f64 / 100.), // last beat: use the tempo
    };
    let b = ((gridbeat.beat_number + 3) % 4) as f64;
    Some(b + (track_time - start) / len)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 175 BPM grid with times rounded to whole ms, like Rekordbox's.
    fn grid(n: u32) -> Vec<anlz::Beat> {
        (0..n)
            .map(|i| anlz::Beat {
                beat_number: (i % 4 + 1) as u16,
                tempo: 17500,
                time: (318.0 + i as f64 * 60000. / 175.).round() as u32,
            })
            .collect()
    }

    #[test]
    fn beat_never_goes_down_within_a_bar() {
        let g = grid(400);
        let mut last = beat_in_grid(&g, 0.4).unwrap();
        let mut t = 0.4;
        while t < 130.0 {
            t += 0.00001; // 10 us, finer than any tick
            let b = beat_in_grid(&g, t).unwrap();
            if b < last {
                // Only allowed when wrapping from the end of a bar to its start
                assert!(last > 3.99 && b < 0.01, "went from {last} to {b} at {t}");
            }
            last = b;
        }
    }

    #[test]
    fn beat_hits_grid_beats_exactly() {
        let g = grid(10);
        for (i, gb) in g.iter().enumerate() {
            let b = beat_in_grid(&g, gb.time as f64 / 1000.).unwrap() % 4.0;
            let expect = ((gb.beat_number + 3) % 4) as f64;
            assert!((b - expect).abs() < 1e-9, "beat {i}: {b}, expected {expect}");
        }
    }

    #[test]
    fn no_grid_no_beat() {
        assert!(beat_in_grid(&[], 1.0).is_none());
    }
}

struct TrackTrackerResult {
    beat: f32,
    original_bpm: f32,
    timing_data_raw: TimingDataRaw,
    phrase: String,
    next_phrase: String,
    next_phrase_in: i32,
}

struct TrackTracker {
    track_changed: bool, // External flag to indicate that the track has changed
    beatgrid: Option<BeatGrid>,
    songstructure: Option<rekordcrate::anlz::SongStructureData>,
}

impl TrackTracker {
    /// Beat in the bar (0..4) at `track_time` seconds, from the grid.
    fn beat_at(&self, track_time: f64) -> Option<f64> {
        beat_in_grid(&self.beatgrid.as_ref()?.beats, track_time)
    }

    fn new() -> Self {
        Self {
            track_changed: false,
            beatgrid: None,
            songstructure: None,
        }
    }

    fn update(
        &mut self,
        rb: &Rekordbox,
        offset_samples: i64,
        deck: usize,
    ) -> Result<TrackTrackerResult, MemoryReadError> {
        let mut td = rb.read_timing_data(deck)?;
        if td.current_bpm == 0.0 {
            td.current_bpm = 120.0;
        }

        

        let mut beat = 0.0;
        let mut original_bpm = 120.0;

        let time_now = (td.sample_position + offset_samples) as f32 / 44100.;
        let mut beat_idx: usize = 0;
        if let Some(grid) = self.beatgrid.as_ref().filter(|g| !g.beats.is_empty()) {
            for gridbeat in grid.beats.iter() {
                if gridbeat.time as f32 / 1000. >= time_now {
                    break;
                }
                beat_idx += 1;
            }
            beat_idx = beat_idx.saturating_sub(1);
            let gridbeat = &grid.beats[beat_idx];
            // println!("{} - {}", time, time_now);
            let remainder = time_now - gridbeat.time as f32 / 1000.;
            original_bpm = gridbeat.tempo as f32 / 100.0;
            let spb = 1. / (gridbeat.tempo as f32 / 100. / 60.0);

            let b = (gridbeat.beat_number + 3) % 4;
            // println!("{b} {idx}");
            beat = b as f32 + remainder / spb;
        }


        let beat_num = beat_idx + 1;

        let mut tout = TrackTrackerResult {
            beat,
            original_bpm,
            timing_data_raw: td,
            phrase: "".to_string(),
            next_phrase: "".to_string(),
            next_phrase_in: 0,
        };

        let mut phrase_idx: usize = 0;
        if let Some(songstructure) = &self.songstructure {
            // println!("Song structure: {:?}", songstructure);
            for phrase in songstructure.phrases.iter() {
                // println!("beat {} / {beat_idx}", phrase.beat);
                if phrase.beat as usize > beat_num {
                    break;
                }
                phrase_idx += 1;
            }
            phrase_idx = phrase_idx.saturating_sub(1);
            // println!("{phrase_idx} {beat_idx} {:?}", &songstructure.phrases[phrase_idx].kind);
            // println!("Phrase: {beat_num} {}", rb.phraseparser.get_phrase_name(&songstructure.mood, &songstructure.phrases[phrase_idx]));
            tout.phrase = rb.phraseparser.get_phrase_name(&songstructure.mood, &songstructure.phrases[phrase_idx]);
            if phrase_idx + 1 < songstructure.phrases.len() {
                let next_phrase = &songstructure.phrases[phrase_idx + 1];
                let next_phrase_in = next_phrase.beat as i32 - beat_num as i32;
                tout.next_phrase = rb.phraseparser.get_phrase_name(&songstructure.mood, next_phrase);
                tout.next_phrase_in = next_phrase_in;
                // println!("{}: {next_phrase_in}", rb.phraseparser.get_phrase_name(&songstructure.mood, next_phrase));
            }
        }

        Ok(tout)
    }
}
