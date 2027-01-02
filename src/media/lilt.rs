//! Lilt 的本地歌词缓存。Lilt 每播放一首歌会把 QQ 音乐的歌词存到
//! `<缓存目录>/Lilt/songs/lyrics/<歌曲编号>.json`，字段 `timed` 是 QRC 逐字歌词，
//! `lrc` 是普通逐行歌词。这里只按歌名、歌手和时长匹配缓存，不读账号或音频。
use super::{
    get, parse_lrc, plain, player_id, roaming,
    timed::Sheet,
};
use crate::qrc::norm;
use serde::Deserialize;
use std::{
    borrow::Cow,
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::{Duration, SystemTime},
};

const MAX_LYRIC: u64 = 2 << 20;
const MAX_INDEX: u64 = 8 << 20;
const MAX_FILES: usize = 20000;

#[derive(Deserialize, Default)]
struct CachedFile {
    #[serde(default)]
    lrc: String,
    #[serde(default)]
    timed: String,
}

#[derive(Deserialize)]
struct CachedTracks {
    #[serde(default)]
    tracks: Vec<CachedTrack>,
}

#[derive(Deserialize)]
struct CachedTrack {
    track: Track,
}

#[derive(Deserialize)]
struct Track {
    id: i64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    ar: Vec<Artist>,
    #[serde(default)]
    dt: f64,
}

#[derive(Deserialize)]
struct Artist {
    #[serde(default)]
    name: String,
}

struct TrackMeta {
    name: String,
    artist: String,
    duration: f64,
}

fn read_file(path: &Path, max: u64) -> Option<Vec<u8>> {
    let info = std::fs::metadata(path).ok()?;
    if !info.is_file() || info.len() > max {
        return None;
    }
    let data = std::fs::read(path).ok()?;
    (data.len() as u64 <= max).then_some(data)
}

fn lyrics_dir(appdata: &Path, local: Option<&Path>) -> Option<PathBuf> {
    let settings = read_file(&appdata.join("settings.json"), MAX_INDEX)
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
    if let Some(dir) = settings
        .as_ref()
        .and_then(|v| v.get("cacheDir"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(Path::new)
        .filter(|p| p.is_absolute())
    {
        return Some(dir.join("Lilt").join("songs").join("lyrics"));
    }
    Some(local?.join("Lilt").join("songs").join("lyrics"))
}

fn track_index(path: &Path) -> Option<HashMap<i64, TrackMeta>> {
    let data = read_file(path, MAX_INDEX)?;
    let file = serde_json::from_slice::<CachedTracks>(&data).ok()?;
    Some(file.tracks
        .into_iter()
        .filter_map(|entry| {
            let t = entry.track;
            let artist = t
                .ar
                .into_iter()
                .map(|a| a.name)
                .filter(|s| !s.trim().is_empty())
                .collect::<Vec<_>>()
                .join(", ");
            (t.id > 0).then_some((
                t.id,
                TrackMeta { name: t.name, artist, duration: t.dt / 1000. },
            ))
        })
        .collect())
}

fn tag_value(text: &str, key: &str) -> String {
    let prefix = format!("[{key}:");
    for line in text.lines() {
        let line = line.trim();
        let Some(at) = line.find(&prefix) else { continue };
        let rest = &line[at + prefix.len()..];
        if let Some(end) = rest.find(']') {
            let value = rest[..end].trim();
            if !value.is_empty() {
                return value.to_owned();
            }
        }
    }
    String::new()
}

/// QRC 里的 `[ti:]`、`[ar:]` 可能带版本后缀、省略合作歌手，甚至为空；只用来匹配，
/// 真正取歌词时仍按文件里的原始数据解析。
fn lyric_meta(file: &CachedFile) -> (String, String) {
    let (mut title, mut artist) = (String::new(), String::new());
    for raw in [&file.timed, &file.lrc] {
        if raw.is_empty() {
            continue;
        }
        let text = if raw.contains("LyricContent=\"") {
            Cow::Owned(crate::qrc::unxml(raw))
        } else {
            Cow::Borrowed(raw.as_str())
        };
        if title.is_empty() {
            title = tag_value(&text, "ti");
        }
        if artist.is_empty() {
            artist = tag_value(&text, "ar");
        }
    }
    (title, artist)
}

/// 0 是完整姓名或合作歌手集合相同，1 是有共同的完整歌手名；越小越可信。
fn artist_match(a: &str, b: &str) -> Option<u8> {
    let (full_a, full_b) = (norm(a), norm(b));
    if full_a.is_empty() || full_b.is_empty() {
        return None;
    }
    let split = |s: &str| {
        let mut parts = s
            .split(['/', '／', ',', '，', '、', ';', '；', '&', '＆'])
            .map(norm)
            .filter(|v| !v.is_empty())
            .collect::<Vec<_>>();
        parts.sort_unstable();
        parts.dedup();
        parts
    };
    let (left, right) = (split(a), split(b));
    if full_a == full_b || !left.is_empty() && left == right {
        return Some(0);
    }
    left.iter().any(|x| right.contains(x)).then_some(1)
}

fn title_matches(a: &str, b: &str) -> bool {
    let (a, b) = (plain(a), plain(b));
    !a.is_empty() && a == b
}

/// 返回 (歌手是否精确匹配, 标题是否原样相等, 是否不知道时长, 时长差)。越小越像。
type Score = (u8, u8, u8, f64);

fn score(
    cand_title: &str,
    cand_artist: &str,
    cand_dur: Option<f64>,
    artist: &str,
    title: &str,
    dur: f64,
) -> Option<Score> {
    if !title_matches(cand_title, title) {
        return None;
    }
    let artist_exact = artist_match(cand_artist, artist)?;
    let diff = match cand_dur.filter(|d| *d > 0.) {
        Some(d) if dur > 0. => {
            let diff = (d - dur).abs();
            if diff > 2.5 {
                return None;
            }
            diff
        }
        _ => f64::INFINITY,
    };
    let exact = cand_title.trim().to_lowercase() == title.trim().to_lowercase();
    Some((artist_exact, u8::from(!exact), u8::from(diff.is_infinite()), diff))
}

fn instrumental(text: &str) -> bool {
    text.contains("此歌曲为没有填词的纯音乐")
}

fn sheet_of(file: &CachedFile) -> Option<Sheet> {
    if !file.timed.is_empty() {
        if instrumental(&file.timed) {
            return Some((Vec::new(), Default::default()));
        }
        let sheet = crate::qrc::parse(&file.timed);
        if !sheet.0.is_empty() {
            return Some(sheet);
        }
    }
    if !file.lrc.is_empty() {
        if instrumental(&file.lrc) {
            return Some((Vec::new(), Default::default()));
        }
        let lines = parse_lrc(&file.lrc);
        if !lines.is_empty() {
            return Some((lines, Default::default()));
        }
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: SystemTime,
}

impl FileStamp {
    fn from_metadata(meta: &std::fs::Metadata, max: u64) -> Option<Self> {
        if !meta.is_file() || meta.len() > max {
            return None;
        }
        Some(Self { len: meta.len(), modified: meta.modified().ok()? })
    }

    fn read(path: &Path, max: u64) -> Option<Self> {
        Self::from_metadata(&std::fs::metadata(path).ok()?, max)
    }
}

#[derive(Debug, PartialEq, Eq)]
struct LyricEntry {
    path: PathBuf,
    id: i64,
    stamp: FileStamp,
}

/// 每次只枚举一次目录，筛选合法编号并保留文件大小和修改时间。
fn scan(folder: &Path) -> Vec<LyricEntry> {
    let mut files = Vec::new();
    let Ok(entries) = std::fs::read_dir(folder) else { return files };
    for entry in entries.flatten().take(MAX_FILES) {
        let path = entry.path();
        if !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("json")) {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else { continue };
        if stem.is_empty() || stem.len() > 20 || !stem.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(id) = stem.parse::<i64>() else { continue };
        if id <= 0 {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let Some(stamp) = FileStamp::from_metadata(&meta, MAX_LYRIC) else { continue };
        files.push(LyricEntry { path, id, stamp });
    }
    files.sort_unstable_by(|a, b| {
        b.stamp.modified.cmp(&a.stamp.modified).then_with(|| a.path.cmp(&b.path))
    });
    files
}

/// 只保留歌词标签，不把歌词正文长期留在内存里。
struct CachedTags {
    stamp: FileStamp,
    tags: Option<(String, String)>,
}

#[derive(Default)]
struct TagCache {
    entries: HashMap<PathBuf, CachedTags>,
    #[cfg(test)]
    reads: usize,
}

impl TagCache {
    fn read(&mut self, path: &Path) -> Option<Vec<u8>> {
        #[cfg(test)]
        { self.reads += 1; }
        read_file(path, MAX_LYRIC)
    }

    fn sheet(&mut self, path: &Path) -> Option<Sheet> {
        let file = serde_json::from_slice(&self.read(path)?).ok()?;
        sheet_of(&file)
    }

    fn tags(&mut self, entry: &LyricEntry) -> Option<&(String, String)> {
        if !self.entries.get(&entry.path).is_some_and(|c| c.stamp == entry.stamp) {
            // 读取失败可能是 Lilt 正在写入，留给后续重试。稳定的无效 JSON 则无需反复解析。
            let data = self.read(&entry.path)?;
            let tags = serde_json::from_slice::<CachedFile>(&data).ok().as_ref().map(lyric_meta);
            if FileStamp::read(&entry.path, MAX_LYRIC) != Some(entry.stamp) {
                return None;
            }
            self.entries.insert(entry.path.clone(), CachedTags { stamp: entry.stamp, tags });
        }
        self.entries.get(&entry.path)?.tags.as_ref()
    }

    fn find(
        &mut self,
        files: &[LyricEntry],
        index: &HashMap<i64, TrackMeta>,
        artist: &str,
        title: &str,
        dur: f64,
    ) -> Option<Sheet> {
        let current: HashMap<_, _> = files.iter().map(|f| (&f.path, f.stamp)).collect();
        self.entries.retain(|path, cached| current.get(path) == Some(&cached.stamp));

        // 先按可信度和修改时间挑选索引中最好的可用歌词。
        let mut candidates = files.iter().filter_map(|entry| {
            let meta = index.get(&entry.id)?;
            let s = score(&meta.name, &meta.artist, Some(meta.duration), artist, title, dur)?;
            Some((s, entry))
        }).collect::<Vec<_>>();
        candidates.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        let mut best: Option<(Score, Sheet)> = None;
        for (s, entry) in candidates {
            if let Some(sheet) = self.sheet(&entry.path) {
                // 标签不提供时长，无法优于歌手和标题都精确匹配的索引。
                if s.0 == 0 && s.1 == 0 {
                    return Some(sheet);
                }
                best = Some((s, sheet));
                break;
            }
        }

        // 索引缺失或过时的文件也有机会胜过模糊匹配，同分时保留已有候选。
        for entry in files {
            if let Some(meta) = index.get(&entry.id) {
                // 已按索引评分或因时长冲突排除，不能用省略合作歌手的标签重新评分。
                if title_matches(&meta.name, title) && artist_match(&meta.artist, artist).is_some() {
                    continue;
                }
            }
            let Some((qt, qa)) = self.tags(entry) else { continue };
            let Some(s) = score(qt, qa, None, artist, title, dur) else { continue };
            if best.as_ref().is_none_or(|(b, _)| s < *b) {
                if let Some(sheet) = self.sheet(&entry.path) {
                    best = Some((s, sheet));
                }
            }
        }
        best.map(|(_, sheet)| sheet)
    }
}

#[derive(Default)]
struct IndexCache {
    path: PathBuf,
    stamp: Option<FileStamp>,
    tracks: HashMap<i64, TrackMeta>,
}

impl IndexCache {
    fn get(&mut self, path: &Path, stamp: Option<FileStamp>) -> &HashMap<i64, TrackMeta> {
        if self.path != path || self.stamp != stamp {
            self.path = path.to_owned();
            self.stamp = None;
            self.tracks.clear();
            if let Some(stamp) = stamp {
                if let Some(tracks) = track_index(path) {
                    self.tracks = tracks;
                    self.stamp = Some(stamp);
                }
            }
        }
        &self.tracks
    }
}

#[derive(Default)]
struct LookupCache {
    index: IndexCache,
    tags: TagCache,
}

static CACHE: LazyLock<Mutex<LookupCache>> = LazyLock::new(|| Mutex::new(LookupCache::default()));

/// 切歌后 Lilt 写入歌词缓存可能有延迟；在仍播放同一首歌时短暂重试。
pub(super) fn lookup(artist: &str, title: &str, dur: f64) -> Option<Sheet> {
    let appdata = roaming()?.join("Lilt");
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    let folder = lyrics_dir(&appdata, local.as_deref())?;
    lookup_in(&folder, &appdata.join("cached-tracks.json"), &CACHE, artist, title, dur, || {
        get(|n| (player_id(&n.app) == "lilt" && n.artist == artist && n.title == title).then_some(n.dur)).flatten()
    })
}

fn lookup_in(
    folder: &Path,
    index_path: &Path,
    cache: &Mutex<LookupCache>,
    artist: &str,
    title: &str,
    mut dur: f64,
    mut current_duration: impl FnMut() -> Option<f64>,
) -> Option<Sheet> {
    let mut seen = None;
    for attempt in 0..8 {
        if attempt != 0 {
            std::thread::sleep(Duration::from_millis(450));
            // 标题可能先于时间轴更新，保留同一首歌最近一次有效的时长。
            let latest = current_duration()?;
            if latest > 0. {
                dur = latest;
            }
        }
        let files = scan(folder);
        let index_stamp = FileStamp::read(index_path, MAX_INDEX);
        let state = (index_stamp, files, dur);
        if attempt != 0 && attempt != 7 && seen.as_ref() == Some(&state) {
            continue;
        }
        let mut cache = cache.lock().ok()?;
        let LookupCache { index, tags } = &mut *cache;
        if let Some(sheet) = tags.find(&state.1, index.get(index_path, index_stamp), artist, title, dur) {
            return Some(sheet);
        }
        seen = Some(state);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::timed;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("deskglaze-lilt-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_lyric(folder: &Path, id: i64, lrc: &str, timed: &str) {
        std::fs::create_dir_all(folder).unwrap();
        let body = serde_json::json!({"lrc": lrc, "translation": "", "timed": timed});
        std::fs::write(folder.join(format!("{id}.json")), body.to_string()).unwrap();
    }

    fn write_lyric_at(folder: &Path, id: i64, lrc: &str, timed: &str, at: SystemTime) {
        write_lyric(folder, id, lrc, timed);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(folder.join(format!("{id}.json")))
            .unwrap();
        file.set_times(std::fs::FileTimes::new().set_modified(at)).unwrap();
    }

    fn find(folder: &Path, index: &HashMap<i64, TrackMeta>, artist: &str, title: &str, dur: f64) -> Option<Sheet> {
        TagCache::default().find(&scan(folder), index, artist, title, dur)
    }

    #[test]
    fn cache_dir_prefers_absolute_setting_and_falls_back_to_local() {
        let root = temp("settings");
        let appdata = root.join("Roaming");
        let local = root.join("Local");
        std::fs::create_dir_all(&appdata).unwrap();
        let base = lyrics_dir(&appdata, Some(&local)).unwrap();
        assert_eq!(base, local.join("Lilt").join("songs").join("lyrics"));

        let custom = root.join("Music");
        std::fs::write(appdata.join("settings.json"), serde_json::json!({"cacheDir": custom.to_string_lossy()}).to_string()).unwrap();
        assert_eq!(lyrics_dir(&appdata, Some(&local)).unwrap(), custom.join("Lilt").join("songs").join("lyrics"));

        std::fs::write(appdata.join("settings.json"), r#"{"cacheDir":"relative"}"#).unwrap();
        assert_eq!(lyrics_dir(&appdata, Some(&local)).unwrap(), base);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn finds_qrc_lyrics_by_metadata_title_suffix_and_artists() {
        let root = temp("qrc");
        let folder = root.join("lyrics");
        let timed = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<QrcInfos>\n<Lyric_1 LyricType=\"1\" LyricContent=\"[ti:Song (Clean)]\n[ar:A]\n[offset:0]\n[1000,800]H(1000,200)i(1200,600)\n\"/>\n</QrcInfos>";
        write_lyric(&folder, 101, "", timed);
        let sheet = find(&folder, &HashMap::new(), "A, B", "Song", 180.).unwrap();
        assert_eq!(sheet.0[0], (1., "Hi".to_owned()));
        assert_eq!(sheet.1.len(), 1);
        assert_eq!(timed::progress(&sheet.1[0], 1.6), Some((1, 2, 2. / 3.)));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn falls_back_to_cached_track_metadata_and_duration() {
        let root = temp("index");
        let folder = root.join("lyrics");
        write_lyric(&folder, 202, "", "<QrcInfos><Lyric_1 LyricContent=\"[ti:]\n[ar:]\n[0,500]La(0,500)\"/></QrcInfos>");
        let mut index = HashMap::new();
        index.insert(202, TrackMeta { name: "Song".into(), artist: "A, B".into(), duration: 201. });
        let sheet = find(&folder, &index, "A, B", "Song", 201.4).unwrap();
        assert_eq!(sheet.0[0].1, "La");
        assert!(find(&folder, &index, "A, B", "Song", 100.).is_none());
        assert!(find(&folder, &index, "C", "Song", 201.).is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reads_lrc_and_recognizes_instrumental() {
        let root = temp("lrc");
        let folder = root.join("lyrics");
        write_lyric(&folder, 303, "[ti:Song]\n[ar:A]\n[00:01.50]Line", "");
        let sheet = find(&folder, &HashMap::new(), "A", "Song", 0.).unwrap();
        assert_eq!(sheet.0, vec![(1.5, "Line".to_owned())]);
        assert!(sheet.1.is_empty());

        write_lyric(&folder, 404, "[00:00:00]此歌曲为没有填词的纯音乐，请您欣赏", "");
        let mut index = HashMap::new();
        index.insert(404, TrackMeta { name: "Pure".into(), artist: "A".into(), duration: 80. });
        let sheet = find(&folder, &index, "A", "Pure", 80.).unwrap();
        assert!(sheet.0.is_empty() && sheet.1.is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn indexed_duration_conflict_does_not_fall_back_to_lyric_tags() {
        let root = temp("duration");
        let folder = root.join("lyrics");
        write_lyric(&folder, 505, "", "<QrcInfos><Lyric_1 LyricContent=\"[ti:Song]\n[ar:A]\n[0,500]La(0,500)\"/></QrcInfos>");
        let mut index = HashMap::new();
        index.insert(505, TrackMeta { name: "Song".into(), artist: "A".into(), duration: 201. });
        assert!(find(&folder, &index, "A", "Song", 100.).is_none());
        assert!(find(&folder, &index, "A", "Song", 201.).is_some());

        // 索引仅因歌名不匹配而失败时，仍允许使用歌词标签回退。
        index.insert(505, TrackMeta { name: "Other".into(), artist: "A".into(), duration: 201. });
        assert!(find(&folder, &index, "A", "Song", 100.).is_some());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn skips_empty_candidate_and_prefers_exact_duration() {
        let root = temp("candidates");
        let folder = root.join("lyrics");
        let now = SystemTime::now();
        let older = now - Duration::from_secs(10);
        let newer = now - Duration::from_secs(1);
        write_lyric_at(&folder, 606, "", "<QrcInfos><Lyric_1 LyricContent=\"[ti:Song (Clean)]\n[ar:A]\n[0,500]Old(0,500)\"/></QrcInfos>", older);
        write_lyric_at(&folder, 607, "", "<QrcInfos><Lyric_1 LyricContent=\"[ti:Song]\n[ar:A]\n[0,500]New(0,500)\"/></QrcInfos>", newer);
        let mut index = HashMap::new();
        index.insert(606, TrackMeta { name: "Song".into(), artist: "A".into(), duration: 100. });
        let sheet = find(&folder, &index, "A", "Song", 100.).unwrap();
        assert_eq!(sheet.0[0].1, "Old");

        // 两个候选同分时，只有元数据没有歌词的新文件不能挡住较旧的候选。
        write_lyric_at(&folder, 607, "", "<QrcInfos><Lyric_1 LyricContent=\"[ti:Song (Clean)]\n[ar:A]\n\"/></QrcInfos>", newer);
        index.clear();
        let sheet = find(&folder, &index, "A", "Song", 100.).unwrap();
        assert_eq!(sheet.0[0].1, "Old");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn exact_solo_tag_beats_indexed_duet_even_if_its_tag_omits_the_partner() {
        let root = temp("solo");
        let folder = root.join("lyrics");
        let now = SystemTime::now();
        write_lyric_at(&folder, 701, "[ti:Song]\n[ar:A]\n[00:01.00]Duet", "", now);
        write_lyric_at(&folder, 702, "[ti:Song]\n[ar:A]\n[00:01.00]Solo", "", now - Duration::from_secs(10));
        let mut index = HashMap::new();
        index.insert(701, TrackMeta { name: "Song".into(), artist: "A, B".into(), duration: 100. });
        let sheet = find(&folder, &index, "A", "Song", 100.).unwrap();
        assert_eq!(sheet.0[0].1, "Solo");
        let sheet = find(&folder, &index, "A, B", "Song", 100.).unwrap();
        assert_eq!(sheet.0[0].1, "Duet");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_similar_artist_names_and_prefers_exact_artist() {
        let root = temp("artist");
        let folder = root.join("lyrics");
        let now = SystemTime::now();
        write_lyric_at(&folder, 707, "[ti:Demo]\n[ar:王菲菲]\n[00:01.00]Wrong", "", now - Duration::from_secs(1));
        assert!(find(&folder, &HashMap::new(), "王菲", "Demo", 100.).is_none());

        write_lyric_at(&folder, 708, "[ti:Demo (Clean)]\n[ar:王菲]\n[00:01.00]Right", "", now - Duration::from_secs(10));
        let mut index = HashMap::new();
        index.insert(707, TrackMeta { name: "Demo".into(), artist: "王菲菲".into(), duration: 100. });
        index.insert(708, TrackMeta { name: "Demo (Clean)".into(), artist: "王菲".into(), duration: 100. });
        let sheet = find(&folder, &index, "王菲", "Demo", 100.).unwrap();
        assert_eq!(sheet.0[0].1, "Right");

        assert_eq!(artist_match("王菲, 李健", "李健／王菲"), Some(0));
        assert_eq!(artist_match("王菲", "王菲、李健"), Some(1));
        assert_eq!(artist_match("王菲菲、李健", "王菲"), None);
        assert_eq!(artist_match("Taylor Swift", "taylor swift"), Some(0));
        assert!(score("Demo (Clean)", "王菲", Some(100.), "王菲", "Demo", 100.)
            < score("Demo", "王菲、李健", Some(100.), "王菲", "Demo", 100.));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn snapshot_tracks_individual_file_and_index_changes() {
        let root = temp("stamp");
        let folder = root.join("lyrics");
        let index = root.join("cached-tracks.json");
        let future = SystemTime::now() + Duration::from_secs(3600);
        write_lyric_at(&folder, 808, "", "one", future);
        write_lyric_at(&folder, 809, "", "two", future - Duration::from_secs(60));
        std::fs::write(&index, "{}").unwrap();
        let first = (FileStamp::read(&index, MAX_INDEX), scan(&folder));
        write_lyric_at(&folder, 809, "", "two", future - Duration::from_secs(30));
        let second = (FileStamp::read(&index, MAX_INDEX), scan(&folder));
        assert_ne!(first, second);
        std::fs::write(&index, "{\"tracks\":[]}").unwrap();
        assert_ne!(second, (FileStamp::read(&index, MAX_INDEX), scan(&folder)));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn large_cache_prioritizes_index_and_reuses_tags_on_miss_and_retry() {
        use std::time::Instant;
        const COUNT: i64 = 2000;
        let root = temp("large-cache");
        let folder = root.join("lyrics");
        let index_path = root.join("cached-tracks.json");
        let lrc = format!("[ti:Other]\n[ar:A]\n[00:01.00]{}", "x".repeat(8192));
        for id in 1..=COUNT {
            write_lyric(&folder, id, &lrc, "");
        }
        let mut index = HashMap::new();
        index.insert(COUNT, TrackMeta { name: "Song".into(), artist: "A".into(), duration: 100. });
        let mut cache = TagCache::default();
        let now = Instant::now();
        assert!(cache.find(&scan(&folder), &index, "A", "Song", 100.).is_some());
        eprintln!("索引命中：{:?}，读取 {} 个歌词文件", now.elapsed(), cache.reads);
        assert_eq!(cache.reads, 1);

        index.clear();
        let now = Instant::now();
        assert!(cache.find(&scan(&folder), &index, "A", "Miss", 100.).is_none());
        eprintln!("冷缓存未命中：{:?}，读取 {} 个歌词文件", now.elapsed(), cache.reads - 1);
        assert_eq!(cache.reads, COUNT as usize + 1);
        let reads = cache.reads;
        let now = Instant::now();
        assert!(cache.find(&scan(&folder), &index, "A", "Another", 100.).is_none());
        eprintln!("第二次切歌未命中：{:?}，读取 {} 个歌词文件", now.elapsed(), cache.reads - reads);
        assert_eq!(cache.reads, reads);

        // 在真实重试循环中模拟 Lilt 延迟覆盖一个已有文件，确认只重新读取变化的文件。
        let cache = Mutex::new(LookupCache { tags: cache, ..Default::default() });
        let mut retries = 0;
        let sheet = lookup_in(&folder, &index_path, &cache, "A", "Delayed", 100., || {
            retries += 1;
            if retries == 1 {
                write_lyric(&folder, COUNT, "[ti:Delayed]\n[ar:A]\n[00:01.00]Ready", "");
            }
            Some(100.)
        }).unwrap();
        assert_eq!(sheet.0[0].1, "Ready");
        assert_eq!(retries, 1);
        assert_eq!(cache.lock().unwrap().tags.reads - reads, 2);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn retries_use_late_duration_without_cache_changes() {
        let root = temp("late-duration");
        let folder = root.join("lyrics");
        let index_path = root.join("cached-tracks.json");
        write_lyric(&folder, 101, "[ti:Song]\n[ar:A]\n[00:01.00]Line", "");
        std::fs::write(&index_path, r#"{"tracks":[{"track":{"id":101,"name":"Song","ar":[{"name":"A"}],"dt":240000}}]}"#).unwrap();
        let cache = Mutex::new(LookupCache::default());
        let mut retries = 0;
        let sheet = lookup_in(&folder, &index_path, &cache, "A", "Song", 180., || {
            retries += 1;
            Some(if retries == 1 { 0. } else { 240. })
        }).unwrap();
        assert_eq!(sheet.0[0].1, "Line");
        assert_eq!(retries, 2);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn retries_discover_late_index_and_new_lyrics() {
        let root = temp("late-index");
        let folder = root.join("lyrics");
        let index_path = root.join("cached-tracks.json");
        let cache = Mutex::new(LookupCache::default());
        let mut retries = 0;
        let sheet = lookup_in(&folder, &index_path, &cache, "A", "Song", 100., || {
            retries += 1;
            if retries == 1 {
                write_lyric(&folder, 101, "[00:01.00]Line", "");
            } else if retries == 2 {
                std::fs::write(&index_path, r#"{"tracks":[{"track":{"id":101,"name":"Song","ar":[{"name":"A"}],"dt":100000}}]}"#).unwrap();
            }
            Some(100.)
        }).unwrap();
        assert_eq!(sheet.0[0].1, "Line");
        assert_eq!(retries, 2);
        std::fs::remove_dir_all(root).unwrap();
    }
}
