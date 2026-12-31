//! Lilt 的本地歌词缓存。Lilt 每播放一首歌会把 QQ 音乐的歌词存到
//! `<缓存目录>/Lilt/songs/lyrics/<歌曲编号>.json`，字段 `timed` 是 QRC 逐字歌词，
//! `lrc` 是普通逐行歌词。这里只按歌名、歌手和时长匹配缓存，不读账号或音频。
use super::{
    get, parse_lrc, plain, player_id, roaming,
    timed::{self, Sheet},
};
use crate::qrc::norm;
use serde::Deserialize;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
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

fn track_index(appdata: &Path) -> HashMap<i64, TrackMeta> {
    let Some(data) = read_file(&appdata.join("cached-tracks.json"), MAX_INDEX) else {
        return HashMap::new();
    };
    let Ok(file) = serde_json::from_slice::<CachedTracks>(&data) else {
        return HashMap::new();
    };
    file.tracks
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
        .collect()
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
            crate::qrc::unxml(raw)
        } else {
            raw.clone()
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

/// 0 是完全匹配或合作歌手集合相同，1 是包含/部分歌手匹配；越小越可信。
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
    let long_enough = full_a.chars().count() >= 2 && full_b.chars().count() >= 2;
    if long_enough && (full_a.contains(&full_b) || full_b.contains(&full_a)) {
        return Some(1);
    }
    left.iter().any(|x| right.contains(x)).then_some(1)
}

fn title_matches(a: &str, b: &str) -> bool {
    let (a, b) = (plain(a), plain(b));
    !a.is_empty() && a == b
}

/// 返回 (标题是否原样相等, 歌手是否精确匹配, 是否不知道时长, 时长差)。越小越像。
fn score(
    cand_title: &str,
    cand_artist: &str,
    cand_dur: Option<f64>,
    artist: &str,
    title: &str,
    dur: f64,
) -> Option<(u8, u8, u8, f64)> {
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
    Some((u8::from(!exact), artist_exact, u8::from(diff.is_infinite()), diff))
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

fn find(
    folder: &Path,
    index: &HashMap<i64, TrackMeta>,
    artist: &str,
    title: &str,
    dur: f64,
) -> Option<Sheet> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(folder).ok()?.flatten().take(MAX_FILES) {
        let path = entry.path();
        if !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("json")) {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if stem.is_empty()
            || stem.len() > 20
            || !stem.bytes().all(|b| b.is_ascii_digit())
        {
            continue;
        }
        let Ok(id) = stem.parse::<i64>() else { continue };
        if id <= 0 {
            continue;
        }
        let at = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        files.push((at, path, id));
    }
    files.sort_unstable_by(|a, b| b.0.cmp(&a.0));

    let mut best: Option<((u8, u8, u8, f64), Sheet)> = None;
    for (_, path, id) in files {
        let Some(data) = read_file(&path, MAX_LYRIC) else {
            continue;
        };
        let Ok(file) = serde_json::from_slice::<CachedFile>(&data) else {
            continue;
        };
        let mut matched = None;
        if let Some(meta) = index.get(&id) {
            let identity = title_matches(&meta.name, title) && artist_match(&meta.artist, artist).is_some();
            if identity && meta.duration > 0. && dur > 0. && (meta.duration - dur).abs() > 2.5 {
                continue;
            }
            matched = score(
                &meta.name,
                &meta.artist,
                Some(meta.duration),
                artist,
                title,
                dur,
            );
        }
        let (qt, qa) = lyric_meta(&file);
        if !qt.is_empty() || !qa.is_empty() {
            if let Some(s) = score(&qt, &qa, None, artist, title, dur) {
                if matched.is_none_or(|m| s < m) {
                    matched = Some(s);
                }
            }
        }
        if let Some(s) = matched {
            let better = best.as_ref().is_none_or(|(b, _)| s < *b);
            if better {
                if let Some(sheet) = sheet_of(&file) {
                    best = Some((s, sheet));
                    if s.0 == 0 && s.1 == 0 && s.2 == 0 && s.3 == 0. {
                        break;
                    }
                }
            }
        }
    }
    best.map(|(_, sheet)| sheet)
}

fn file_time(meta: &std::fs::Metadata) -> (u64, u128) {
    let at = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    (meta.len(), at)
}

/// 记录每个文件和索引自身的大小与修改时间；任一文件变化都会改变状态。
fn stamp(folder: &Path, index_path: &Path) -> Vec<(String, u64, u128)> {
    let mut state = Vec::new();
    if let Ok(meta) = std::fs::metadata(index_path) {
        let (len, at) = file_time(&meta);
        state.push(("cached-tracks.json".to_owned(), len, at));
    }
    if let Ok(entries) = std::fs::read_dir(folder) {
        for entry in entries.flatten().take(MAX_FILES) {
            let Ok(meta) = entry.metadata() else { continue };
            if !meta.is_file() {
                continue;
            }
            let (len, at) = file_time(&meta);
            state.push((entry.file_name().to_string_lossy().into_owned(), len, at));
        }
    }
    state.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    state
}

/// 切歌后 Lilt 写入歌词缓存可能有延迟；在仍播放同一首歌时短暂重试。
pub(super) fn lookup(artist: &str, title: &str, dur: f64) -> Option<Sheet> {
    let appdata = roaming()?.join("Lilt");
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    let folder = lyrics_dir(&appdata, local.as_deref())?;
    let index_path = appdata.join("cached-tracks.json");
    let mut seen = None;
    for attempt in 0..8 {
        if attempt != 0 {
            std::thread::sleep(Duration::from_millis(450));
            if !get(|n| player_id(&n.app) == "lilt" && n.artist == artist && n.title == title)
                .unwrap_or(false)
            {
                return None;
            }
        }
        let state = stamp(&folder, &index_path);
        if attempt != 0 && attempt != 7 && seen.as_ref() == Some(&state) {
            continue;
        }
        seen = Some(state);
        let index = track_index(&appdata);
        if let Some(sheet) = find(&folder, &index, artist, title, dur) {
            return Some(sheet);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn prefers_exact_artist_over_name_containment() {
        let root = temp("artist");
        let folder = root.join("lyrics");
        let now = SystemTime::now();
        write_lyric_at(&folder, 707, "", "<QrcInfos><Lyric_1 LyricContent=\"[ti:Song]\n[ar:王菲菲]\n[0,500]Wrong(0,500)\"/></QrcInfos>", now - Duration::from_secs(1));
        write_lyric_at(&folder, 708, "", "<QrcInfos><Lyric_1 LyricContent=\"[ti:Song]\n[ar:王菲]\n[0,500]Right(0,500)\"/></QrcInfos>", now - Duration::from_secs(10));
        let mut index = HashMap::new();
        index.insert(707, TrackMeta { name: "Song".into(), artist: "王菲菲".into(), duration: 100. });
        index.insert(708, TrackMeta { name: "Song".into(), artist: "王菲".into(), duration: 100. });
        let sheet = find(&folder, &index, "王菲", "Song", 100.).unwrap();
        assert_eq!(sheet.0[0].1, "Right");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stamp_tracks_individual_file_and_index_changes() {
        let root = temp("stamp");
        let folder = root.join("lyrics");
        let index = root.join("cached-tracks.json");
        let future = SystemTime::now() + Duration::from_secs(3600);
        write_lyric_at(&folder, 808, "", "one", future);
        write_lyric_at(&folder, 809, "", "two", future - Duration::from_secs(60));
        std::fs::write(&index, "{}").unwrap();
        let first = stamp(&folder, &index);
        write_lyric_at(&folder, 809, "", "changed", future - Duration::from_secs(30));
        let second = stamp(&folder, &index);
        assert_ne!(first, second);
        std::fs::write(&index, "{\"tracks\":[]}").unwrap();
        assert_ne!(second, stamp(&folder, &index));
        std::fs::remove_dir_all(root).unwrap();
    }
}
