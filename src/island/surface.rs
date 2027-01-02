//! Optional detail surface for island providers. The host owns native handles,
//! gestures and permissions. Only the selected page is projected into JS.
use super::*;
use plugin::Plugin;
use serde_json::{json, Value};

fn short(s: &str) -> String {
    s.chars().take(160).collect()
}

/// 为 46px 高双行文本卡片准备 1–2 行紧凑展示文案
fn clip_two_lines(s: &str) -> Vec<String> {
    let explicit: Vec<String> = s
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(2)
        .map(|l| l.chars().take(80).collect())
        .collect();
    if explicit.len() >= 2 {
        return explicit;
    }
    let one = explicit.into_iter().next().unwrap_or_default();
    if one.is_empty() {
        return vec![];
    }
    let weight = |c: char| if c as u32 > 0xFF { 1.8f32 } else { 1.0f32 };
    let total: f32 = one.chars().map(weight).sum();
    if total <= 22.0 {
        return vec![one];
    }
    let mut acc = 0.0f32;
    let mut split = one.len();
    for (idx, ch) in one.char_indices() {
        acc += weight(ch);
        if acc >= 21.0 {
            split = idx + ch.len_utf8();
            break;
        }
    }
    let first = one[..split].trim_end().to_string();
    let second = one[split..].trim_start().chars().take(80).collect::<String>();
    if second.is_empty() { vec![first] } else { vec![first, second] }
}

// 同前缀的长文本、同尺寸的图片也必须触发新帧。ID 只在有剪贴板权限的当前页发送。
fn clip_item(c: &Clip, k: usize, smart: bool) -> Value {
    if !c.files.is_empty() {
        // Only display names are exported. Paths and the replay payload stay in the host.
        let name = short(&base_name(&c.files[0]));
        let more = if c.files.len() > 1 { format!("+{}", c.files.len()-1) } else { String::new() };
        json!({"index":k,"id":c.id,"files":c.files.len(),"image":false,"text":name,
            "lines":[name,more],"pinned":c.pin,"transform":false})
    } else if let Some(img) = &c.image {
        let dim = format!("{} × {}", img.w, img.h);
        let label = t!("island.image");
        json!({
            "index":k,"id":c.id,"image":true,"w":img.w,"h":img.h,
            "label":label,"dim":dim,
            "text":format!("{label} · {dim}"),
            "pinned":c.pin,"transform":false
        })
    } else {
        let color = match c.kind { Kind::Color(rgb) => Some(format!("#{rgb:06X}")), _ => None };
        json!({
            "index":k,"id":c.id,"image":false,"text":short(&c.text),
            "lines":clip_two_lines(&c.text),"color":color,
            "pinned":c.pin,"transform":smart && c.kind!=Kind::Text
        })
    }
}

impl App {
    pub(super) fn provider_surface(&self, a: A, open: bool) -> Option<Value> {
        let p = self.plugins.isle()?;
        if self.isle_option("scene") != "1" || !p.may("island") || p.js.is_empty() {
            return None;
        }
        let s = &self.isle;
        let page = a.kind();
        let c = self.accent_fg();
        let rgb = |x: f32| (x * 255.0).round() as u8;
        let accent = format!("#{:02X}{:02X}{:02X}", rgb(c.r), rgb(c.g), rgb(c.b));
        let mut v = json!({"page":page,"top":HEAD,"idle":s.rest,"typography":true,"accent":accent});
        self.project_shell(&mut v, p, a, open);
        if self.isle_opt("context") == 1 {
            let ctx = &s.context;
            v["context"] = json!({
                "preview": self.island.as_ref().is_some_and(|i| i.peek),
                "maximized": ctx.maximized, "covered": ctx.covered,
                "app": p.may("window").then_some(&ctx.app),
                "passing": self.island.as_ref().is_some_and(|i| i.passing)
            });
        }
        v["motion"] = json!(1);
        v["header"] = json!(self.isle_opt("header").min(96));
        if matches!(a, A::Music(_)) && p.may("media") {
            if let Some(tone) = media::get(|n| n.tone).filter(|t| *t != 0) {
                v["tone"] = json!(format!("#{tone:06X}"));
            }
        }
        if !open {
            return Some(v);
        }
        if let Some((level, charging)) = self.st.battery {
            v["battery"] = json!({"level":level,"charging":charging});
        }
        if a == A::Tools && self.isle_opt("home_slots") == 1 {
            v["homeSlots"] = json!(self.home_slots());
        }
        let data=match a {
            A::Tools=>{
                let n=unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
                json!({"clock":crate::config::fmt_time("HH:mm",&n),"date":crate::config::fmt_time(t!("date.weekday"),&n),
                    "calendar":{"year":n.wYear,"month":n.wMonth,"day":n.wDay,"weekday":n.wDayOfWeek,"sundayFirst":self.cfg.week_sun},
                    "timers":self.cfg.isle_timers,"dnd":self.cfg.dnd,"dark":sys::DarkScope::from(self.cfg.isle_dark_scope).active(),
                    "muted":self.st.vol.filter(|_|p.may("audio")).map(|v|v.1),"minutes":if s.mins==0 {15}else{s.mins}})
            }
            A::Timer=>json!({"left":s.left().unwrap_or_default().ceil(),"total":s.timer.map(|t|t.1),
                "running":s.timer.is_some_and(|t|t.2.is_none()),"pending":s.ask}),
            A::Watch=>json!({"elapsed":s.passed().unwrap_or_default().floor(),"running":s.watch.is_some_and(|w|w.1.is_some())}),
            A::Music(_) if p.may("media")=>media::get(|n|{
                let (lines,i)=n.lines();
                let rows=self.isle_opt("lines").min(5) as usize;
                let start=i.unwrap_or_default().saturating_sub(rows/2);
                json!({"title":short(&n.title),"artist":short(&n.artist),"playing":n.playing,"seek":n.seek,"transport":n.controls,
                    "muted":self.st.vol.filter(|_|p.may("audio")).map(|v|v.1),
                    "sourceIcon":!n.app.is_empty(),"meter":p.anim,
                    "duration":n.dur,"position":n.position().floor(),"line":i.map(|j|j-start),
                    "wordLine":rows>0 && n.word_progress().is_some(),
                    "lyricsPending":if rows>0 && !n.video { Some(n.lyrics_pending) } else { None },
                    "lyrics":lines.iter().skip(start).take(rows).map(|l|short(&l.1)).collect::<Vec<_>>()})
            }).unwrap_or_default(),
            A::Job(_)|A::Past if p.may("window")=>{
                let (range,at,total)=smart::leaf(s.jobs.len()+s.past.len(),JOB_PAGE,s.leaf);
                let items=range.map(|k|if let Some(j)=s.jobs.get(k) {
                    json!({"index":k,"name":short(&j.name),"value":j.pct,"state":j.state})
                } else {
                    let j=&s.past[k-s.jobs.len()];
                    json!({"index":k-s.jobs.len(),"name":short(&j.0),"completed":true,"failed":j.3})
                }).collect::<Vec<_>>();
                json!({"items":items,"at":at,"total":total})
            }
            A::Sound if p.may("audio")=>json!({"liveVolume":true,"volume":self.st.vol.map(|v|v.0),"muted":self.st.vol.map(|v|v.1),
                "headset":s.headset.as_ref().filter(|_|p.may("devices")).map(|h|json!({"name":short(&h.name),"battery":h.battery})),
                "items":s.outs.iter().take(6).map(|o|json!({"name":short(&o.1),"on":o.2})).collect::<Vec<_>>()}),
            A::Privacy if p.may("devices")=>json!({"mic":s.mic,"camera":s.cam,"muted":s.hush}),
            A::Weather if self.isle_opt("forecast") == 1 => crate::weather::details(self.isle_option("city")),
            A::Clips if p.may("clipboard")=>{
                let (range,at,total)=s.clip_page();
                let smart=self.cfg.val(plugin::ISLE_PREFS,plugin::ISLE_SMART)!=Some("0");
                let items = range.into_iter().map(|k| clip_item(&s.clips[k], k, smart)).collect::<Vec<_>>();
                json!({"items":items,"at":at,"total":total,"winv":s.win_v_mode,
                    "filter":s.clip_filter.category,"hasQuery":!s.clip_filter.query.is_empty(),
                    "editing":s.clip_filter.editing(),"filesEnabled":self.hist_files_on(),
                    "confirmClear":s.clip_filter.confirm.is_some(),"canClear":s.can_clear_matching()})
            }
            A::Shelf if p.may("files")=>{
                let (range,at,total)=smart::leaf(s.shelf.len(),SHELF_PAGE,s.leaf);
                let items=range.filter_map(|i|s.shelf.len().checked_sub(i+1)).map(|k|{
                    let file=&s.shelf[k];
                    json!({"index":k,"name":short(&base_name(file)),"selected":s.pick.contains(file),"missing":s.gone.contains(file)})
                }).collect::<Vec<_>>();
                json!({"items":items,"at":at,"total":total,"undo":!s.undo.is_empty(),"count":self.isle_picked().len()})
            }
            A::Drop if p.may("files")=>json!({}),
            A::Notes if p.may("notifications")=>json!({"allowed":notify::allowed(),"canDismiss":self.isle_opt("note_actions")==1,
                "items":s.notes.1.iter().take(6).map(|(n,b)| json!({"app":short(&n.app),"title":short(&n.title),
                    "lines":b.iter().map(|l|short(l)).collect::<Vec<_>>()})).collect::<Vec<_>>()}),
            _=>Value::Null
        };
        // Only the overview gets summaries. Never export names of files, clipboard
        // text, notification bodies or the native handles for other pages.
        if a == A::Tools && self.isle_opt("overview") == 1 {
            let (cpu, memory) = plugin::load();
            let mut overview = json!({"cpu":cpu,"memory":memory});
            if p.may("files") && self.module_on("show_files") { overview["files"] = json!(s.shelf.len()); }
            if p.may("clipboard") && self.feat("hist") { overview["clipboard"] = json!(s.clips.len()); }
            if p.may("audio") && self.module_on("show_audio") { overview["volume"] = json!(self.st.vol.map(|(v,m)| if m {0.0} else {v})); }
            if p.may("window") && self.feat("jobs") { overview["jobs"] = json!(s.jobs.len()); }
            if p.may("media") && self.isle_hears() {
                overview["media"] = json!(media::get(|m| short(&m.title)));
            }
            if let Some(left) = s.left() { overview["timer"] = json!(left.ceil()); }
            if let Some(elapsed) = s.passed() { overview["watch"] = json!(elapsed.floor()); }
            v["overview"] = overview;
        }
        v["data"] = data;
        Some(v)
    }
}

impl Isle {
    /// A binding can only be invoked from a physical hit region, on its own
    /// page. References are indices into the host projection, never paths.
    pub(super) fn bind(
        &self,
        p: &Plugin,
        a: A,
        b: &str,
        acts: &mut Vec<(String, Act)>,
    ) -> Option<Do> {
        if !p.may("island")
            || p.js.is_empty()
            || p.ext.island.as_ref()?.option("scene") != Some("1")
        {
            return None;
        }
        let (key, k) = match b.split_once('.') {
            Some((key, id)) => (key, id.parse::<usize>().ok()?),
            None => (b, 0),
        };
        let s = self;
        Some(match (a, key) {
            (A::Weather, "prefs") => Do::Prefs,
            (A::Tools, "quick")
                if k < 6 && (k != 1 || p.may("audio")) && (k < 3 || p.may("window")) =>
            {
                Do::Quick(k as u8)
            }
            (A::Tools, "timer") if (1..=86400).contains(&k) => Do::Timer(k as u32),
            (A::Tools, "minutes") if k < 2 => Do::Mins(k == 1),
            (A::Tools | A::Watch, "watch") => Do::Watch,
            (A::Watch, "stop") => Do::WatchStop,
            (A::Timer, "pause") => Do::Pause,
            (A::Timer, "stop") => Do::Stop,
            (A::Timer, "swap") => Do::Swap,
            (A::Timer, "keep") => Do::Nah,
            (A::Timer, "add") if (1..=86400).contains(&k) => Do::Add(k as u32),
            (A::Music(_), "player") if p.may("media") => Do::Player,
            (A::Music(_), "media") if k < 3 && p.may("media") => Do::Media(k as u8),
            (A::Music(_), "seek") if p.may("media") && media::get(|n| n.seek) == Some(true) => Do::Seek,
            (A::Music(_) | A::Sound, "mute") if p.may("audio") => Do::Mute,
            (A::Sound, "volume") if p.may("audio") => Do::Vol,
            (A::Sound, "output") if p.may("audio") && k < s.outs.len() => Do::Out(k),
            (A::Job(_) | A::Past, "job") if p.may("window") => Do::Focus(s.jobs.get(k)?.win),
            (A::Job(_) | A::Past, "past") if p.may("window") && k < s.past.len() => Do::Past(k),
            (A::Shelf | A::Clips | A::Job(_) | A::Past, "leaf") if k < 2 => Do::Leaf(if k == 1 { 1 } else { -1 }),
            (A::Shelf, "clear") if p.may("files") => Do::ClearFiles,
            (A::Shelf, "undo") if p.may("files") => Do::Unclear,
            (A::Shelf, "copy") if p.may("files") && p.may("clipboard") => Do::CopyFiles,
            (A::Shelf, _) if p.may("files") && k < s.shelf.len() => match key {
                "mark" => Do::Mark(k),
                "remove" => Do::Unfile(k),
                "file" => Do::File(k),
                _ => return None,
            },
            (A::Drop, "drop") if k < 2 && p.may("files") && (k == 0 || p.may("clipboard")) => {
                Do::Put(k == 1)
            }
            (A::Clips, "find") if b == "find" && p.may("clipboard") => Do::ClipSearch,
            (A::Clips, "reset") if b == "reset" && p.may("clipboard") => Do::ClipReset,
            (A::Clips, "filter") if k <= 4 && p.may("clipboard") && (k != 3 || p.may("files")) => Do::ClipFilter(k as u8),
            (A::Clips, "askclear") if b == "askclear" && p.may("clipboard") => Do::ClipAsk,
            (A::Clips, "confirmclear") if b == "confirmclear" && p.may("clipboard") && s.clip_filter.confirm.is_some() => Do::ClipConfirm,
            (A::Clips, "clear") if p.may("clipboard") => Do::ClearClips,
            (A::Clips, _) if p.may("clipboard") && b.contains('.') => {
                let clip = s.page_clip(k)?;
                if !clip.files.is_empty() && !p.may("files") { return None; }
                match key {
                    "copy" => Do::Clip(k),
                    "pin" => Do::ClipPin(k),
                    "remove" => Do::ClipDel(k),
                    "transform" if clip.files.is_empty() && clip.image.is_none() => Do::ClipDo(k),
                    _ => return None,
                }
            }
            (A::Notes, _) if p.may("notifications") => {
                if p.ext.island.as_ref()?.option("note_actions") == Some("1") {
                    match key {
                        "remove" if b.starts_with("remove.") && k < s.notes.1.len() => return Some(Do::RemoveNotes(Some(k))),
                        "clear" if b == "clear" && !s.notes.1.is_empty() => return Some(Do::RemoveNotes(None)),
                        _ => {}
                    }
                }
                let action = match key {
                    "ask" => Act::NoteAsk,
                    "note" => s.notes.1.get(k)?.0.act(),
                    _ => return None,
                };
                acts.push((String::new(), action));
                Do::El(acts.len() - 1)
            }
            (A::Privacy, "who") if k < 2 && p.may("devices") => Do::Who(k == 1),
            (A::Privacy, "mic") if p.may("devices") => Do::MicMute,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy)]
pub(super) struct SeekHover {
    pub track: R,
    at: f32,
    left: Option<Instant>,
}

impl SeekHover {
    pub fn active(self) -> bool { self.left.is_none() }

    fn alpha(self) -> f32 {
        self.left.map_or(1., |t| {
            let elapsed = t.elapsed().as_secs_f32() * glide::speed();
            1. - crate::motion::ease(elapsed / glide::QUICK)
        })
    }

    pub fn update(track: R, at: Option<f32>, old: Option<Self>, still: bool) -> Option<Self> {
        if let Some(at) = at { return Some(Self { track, at, left: None }); }
        let mut h = old?;
        if still { return None; }
        h.left.get_or_insert_with(Instant::now);
        (h.alpha() > 0.).then_some(h)
    }
}

fn seek_clock(seconds: f64) -> String {
    let n = seconds as u64;
    if n >= 3600 { format!("{}:{:02}:{:02}", n / 3600, n / 60 % 60, n % 60) }
    else { format!("{:02}:{:02}", n / 60, n % 60) }
}

pub(super) struct SeekTip { x: f32, y: f32, seconds: f64, alpha: f32 }

impl SeekTip {
    pub fn rect(&self, g: &Gfx, bounds: R) -> Option<R> {
        let w = g.width(time_sample(self.seconds as f32), 10.5, true).ceil() + 14.;
        // 在播放按钮和进度条之间留出白色滑块的空间。
        let space = bounds.w - w - 16.;
        if space < 0. || self.y - 23. < bounds.y || self.y > bounds.y + bounds.h { return None; }
        let left = bounds.x + 8.;
        let x = (self.x - w / 2.).clamp(left, left + space);
        Some(R::new(x, self.y - 23., w, 16.))
    }

    pub fn paint(self, g: &Gfx, q: R, opacity: f32) {
        let a = self.alpha * opacity;
        g.fill(q, 5., rgba(0x303034, 0.96 * a));
        g.stroke(q, 5., rgba(0xFFFFFF, 0.13 * a), 0.8);
        g.text(&seek_clock(self.seconds), q, 10.5, true, Al::C, rgba(0xFFFFFF, a));
    }
}

struct SeekStyle { offset: f32, height: f32, radius: f32, bg: C, fg: C, filled: f32 }

// 两层矩形画出的进度条沿用插件的颜色、粗细与圆角。其他画法使用宿主的默认预览。
fn seek_style(body: &[canvas::Op], [x, y, w, h]: [f32; 4]) -> Option<SeekStyle> {
    use canvas::{Ink, Op::Rect};
    body.windows(2).rev().find_map(|pair| {
        let [Rect([left, top, width, height, radius], Ink::Rgba(bg)), Rect([fx, fy, fw, fh, _], Ink::Rgb(fg))] = pair else { return None };
        if *left != x || *width != w || *top < y || top + height > y + h || *height <= 0.
            || fx != left || fy != top || fh != height || *fw < 0. || *fw > w { return None; }
        Some(SeekStyle {
            offset: top - y, height: *height, radius: *radius, filled: *fw,
            bg: rgba(bg >> 8, (bg & 255) as f32 / 255.), fg: rgba(*fg, 1.),
        })
    })
}

pub(super) fn draw_seek(g: &Gfx, body: &[canvas::Op], rect: [f32; 4], q: R,
    preview: Option<f32>, hover: Option<SeekHover>, base: C, accent: C) -> Option<SeekTip> {
    // 气泡跟随鼠标，时间和拖动中的圆点都只预览播放器能到达的位置。
    let (progress, preview, seconds) = media::get(|n| {
        let preview = preview.and_then(|p| n.seek_target(p as f64)).map(|t| t.fraction);
        let seconds = hover.and_then(|h| n.seek_target(h.at as f64)).map(|t| t.position);
        if preview.is_none() && seconds.is_none() { return None; }
        Some(((n.position() / n.dur) as f32, preview, seconds))
    })??;
    let style = seek_style(body, rect);
    let known = style.is_some();
    let style = style.unwrap_or(SeekStyle {
        offset: (q.h / 2.).round() - 2., height: 4., radius: 2.,
        bg: rgba(0xFFFFFF, 0.20), fg: accent, filled: q.w * progress,
    });
    // 仅悬浮时圆点仍对齐插件画出的播放进度。
    let filled = preview.map_or(style.filled.min(q.w), |p| q.w * p);
    let cy = q.y + style.offset + style.height / 2.;
    let alpha = hover.map_or(0., SeekHover::alpha);
    if preview.is_some() || known {
        let h = style.height + alpha;
        let track = R::new(q.x, cy - h / 2., q.w, h);
        // 底图可能已缓存，先擦掉整条旧进度，往回拖也能立即缩短。
        g.clear_rect(track.inset(-1.), base);
        let radius = (style.radius + alpha / 2.).clamp(0., h / 2.);
        g.fill(track, radius, style.bg);
        g.fill(R { w: filled, ..track }, radius.min(filled / 2.), style.fg);
    }
    let hover = hover?;
    let cx = q.x + filled;
    let radius = if preview.is_some() { 6. } else { 5.5 };
    g.circle(cx, cy + 1., radius + 1.5, rgba(0, 0.15 * alpha));
    g.circle(cx, cy + 0.5, radius + 0.6, rgba(0, 0.24 * alpha));
    g.circle(cx, cy, radius, rgba(0xFFFFFF, alpha));
    Some(SeekTip { x: q.x + q.w * hover.at, y: cy, seconds: seconds?, alpha })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_preview_different_contents_get_distinct_frames() {
        let prefix = "x".repeat(160);
        let a = Clip::new(format!("{prefix}A"));
        let b = Clip::new(format!("{prefix}B"));
        let a_item = clip_item(&a, 0, true);
        let b_item = clip_item(&b, 0, true);
        assert_eq!(a_item["text"], b_item["text"]);
        assert_eq!(a_item["lines"], b_item["lines"]);
        assert_ne!(a_item, b_item);
        assert_eq!(a_item["id"], a.id);

        let mut frames = std::collections::VecDeque::new();
        let page = |rev, id| ClipPageSnapshot::sample(rev, &[id]);
        push_clip_snapshot(&mut frames, page(10, a.id));
        push_clip_snapshot(&mut frames, page(10, b.id));
        push_clip_snapshot(&mut frames, page(11, b.id));
        let visible = VisibleClipsState::Rendered(snapshot_for_rev(&frames, 10).unwrap());
        assert_eq!(pending_pick_for_slot(visible, 0), Some(WinVPendingPick::ClipId(a.id)));
        assert_eq!(snapshot_for_rev(&frames, 11).unwrap().ids[0], b.id);
    }

    #[test]
    fn seek_clock_matches_the_player_at_minute_and_hour_boundaries() {
        for (seconds, expected) in [
            (0., "00:00"), (59.99, "00:59"), (60., "01:00"), (1482., "24:42"),
            (3599.9, "59:59"), (3600., "1:00:00"), (360061., "100:01:01"),
        ] {
            assert_eq!(seek_clock(seconds), expected);
        }
    }

    #[test]
    fn seek_hover_releases_the_cursor_before_fading_and_can_resume() {
        let track = R::new(78., 100., 284., 25.);
        let hot = SeekHover::update(track, Some(0.3), None, false).unwrap();
        assert!(hot.active());
        assert!(SeekHover::update(track, None, Some(hot), true).is_none());
        let mut fading = SeekHover::update(track, None, Some(hot), false).unwrap();
        assert!(!fading.active());
        assert_eq!(fading.at, 0.3);
        let next = SeekHover::update(track, Some(0.8), Some(fading), false).unwrap();
        assert!(next.active());
        assert_eq!((next.at, next.alpha()), (0.8, 1.));
        fading.left = Some(Instant::now() - std::time::Duration::from_secs(1));
        assert!(SeekHover::update(track, None, Some(fading), false).is_none());
    }

    #[test]
    fn clipboard_buttons_reject_hidden_slots_and_stale_ids() {
        let p = plugin::test_plugin("host", "api=11\nprovides=island-host\njs=main.js\nopt_scene=1\npermissions=island,clipboard");
        let mut s = Isle::default();
        let mut acts = vec![];
        s.clips = (0..15).map(|i| Clip::new(format!("item {i}"))).collect();
        for i in (0..15).step_by(2) { s.clips[i].pin = true; }
        s.clip_filter.category = 4;
        s.leaf = 1;
        s.remember_clip_page(1);
        for action in ["copy.0", "pin.1", "remove.10", "transform.13", "copy.15"] {
            assert!(s.bind(&p, A::Clips, action, &mut acts).is_none());
        }
        assert_eq!(s.bind(&p, A::Clips, "copy.12", &mut acts), Some(Do::Clip(12)));
        assert_eq!(s.bind(&p, A::Clips, "pin.14", &mut acts), Some(Do::ClipPin(14)));
        s.clips.swap(12, 14);
        assert!(s.bind(&p, A::Clips, "remove.12", &mut acts).is_none());
        s.clips.swap(12, 14);
        s.clips[12] = Clip::new("new item occupying the old slot".into());
        assert!(s.bind(&p, A::Clips, "remove.12", &mut acts).is_none());
        s.clip_filter.category = 0;
        s.clip_filter.query = "occupying".into();
        s.remember_clip_page(2);
        assert_eq!(s.bind(&p, A::Clips, "copy.12", &mut acts), Some(Do::Clip(12)));
        assert!(s.bind(&p, A::Clips, "copy.14", &mut acts).is_none());
    }

    #[test]
    fn file_projection_never_exposes_paths_and_confirm_requires_request() {
        let mut s = Isle::default();
        s.clips.push(Clip::from_files(vec!["C:/private/demo.txt".into(), r"D:\inbox\second.txt".into()], 1));
        s.remember_clip_page(1);
        let item = clip_item(&s.clips[0], 0, true);
        assert_eq!(item["text"], "demo.txt");
        assert_eq!(item["files"], 2);
        for private in ["private", "inbox", "second.txt"] { assert!(!item.to_string().contains(private)); }
        let plugin = |perms| plugin::test_plugin("host", &format!(
            "api=11\nprovides=island-host\njs=main.js\nopt_scene=1\npermissions={perms}"));
        let mut acts = vec![];
        let no_files = plugin("island,clipboard");
        assert!(s.bind(&no_files, A::Clips, "copy.0", &mut acts).is_none());
        let all = plugin("island,clipboard,files");
        assert_eq!(s.bind(&all, A::Clips, "copy.0", &mut acts), Some(Do::Clip(0)));
        assert_eq!(s.bind(&all, A::Clips, "filter.3", &mut acts), Some(Do::ClipFilter(3)));
        assert_eq!(s.bind(&all, A::Clips, "find", &mut acts), Some(Do::ClipSearch));
        for invalid in ["filter.5", "confirmclear", "find.0", "reset.0"] {
            assert!(s.bind(&all, A::Clips, invalid, &mut acts).is_none());
        }
        s.clip_filter.confirm = Some(Instant::now());
        assert_eq!(s.bind(&all, A::Clips, "confirmclear", &mut acts), Some(Do::ClipConfirm));
        assert!(s.bind(&plugin("island,files"), A::Clips, "find", &mut acts).is_none());
        assert!(s.bind(&all, A::Tools, "confirmclear", &mut acts).is_none());
    }

    #[test]
    fn seek_preview_preserves_the_providers_track_only_inside_the_binding() {
        let ops = canvas::parse("rect 78 111 284 4 2 #FFFFFF32; rect 78 111 230 4 2 #75EAD3");
        let style = seek_style(&ops, [78., 100., 284., 25.]).unwrap();
        assert_eq!((style.offset, style.height, style.radius, style.filled), (11., 4., 2., 230.));
        assert_eq!(style.fg, rgba(0x75EAD3, 1.));
        assert!(seek_style(&ops, [78., 60., 284., 25.]).is_none());
        assert!(seek_style(&ops[..1], [78., 100., 284., 25.]).is_none());
    }
    #[test]
    fn bindings_are_page_and_permission_scoped() {
        let mut s = Isle::default();
        let mut acts = vec![];
        let plug = |perms: &str| {
            plugin::test_plugin(
                "host",
                &format!(
                    "api=10\nprovides=island-host\njs=main.js\nopt_scene=1\nopt_note_actions=1\npermissions={perms}"
                ),
            )
        };
        let p = plug("island");
        assert_eq!(
            s.bind(&p, A::Tools, "timer.300", &mut acts),
            Some(Do::Timer(300))
        );
        assert!(s.bind(&p, A::Tools, "timer.86401", &mut acts).is_none());
        assert!(s.bind(&p, A::Sound, "timer.300", &mut acts).is_none());
        assert!(s.bind(&p, A::Sound, "volume", &mut acts).is_none());
        let p = plug("audio,island,files");
        assert_eq!(s.bind(&p, A::Sound, "volume", &mut acts), Some(Do::Vol));
        assert!(s.bind(&p, A::Shelf, "file.0", &mut acts).is_none());
        assert!(s.bind(&p, A::Shelf, "copy", &mut acts).is_none());
        assert!(s.bind(&p, A::Shelf, "file.C:\\test", &mut acts).is_none());
        let allowed = plug("island,notifications");
        assert!(s.bind(&allowed, A::Notes, "clear", &mut acts).is_none());
        s.notes.1.push((notify::Note { id: 8, pid: 0, app: "test".into(), aumid: "app".into(),
            title: "title".into(), body: "body".into(), time: 0 }, vec![]));
        for action in ["remove.0", "clear"] {
            assert!(s.bind(&p, A::Notes, action, &mut acts).is_none());
            assert!(s.bind(&allowed, A::Tools, action, &mut acts).is_none());
        }
        for bad in ["remove", "remove.1", "remove.-1", "clear.0"] {
            assert!(s.bind(&allowed, A::Notes, bad, &mut acts).is_none());
        }
        assert_eq!(s.bind(&allowed, A::Notes, "remove.0", &mut acts), Some(Do::RemoveNotes(Some(0))));
        assert_eq!(s.bind(&allowed, A::Notes, "clear", &mut acts), Some(Do::RemoveNotes(None)));
        assert!(acts.is_empty());
    }
}

/// Cache at most one immutable provider canvas for the duration of a transition.
/// Covers, pointer feedback, seek bars and all hit tests stay live.
pub(super) struct MotionLayer {
    key: (u64, usize, usize, u32, u32, u32, u32),
    image: Option<ID2D1Bitmap>,
}

impl MotionLayer {
    pub(super) fn prepare<'a>(
        cache: &'a mut Option<Self>,
        g: &Gfx,
        frame: Option<&plugin::Frame>,
        width: f32,
        height: f32,
        header: f32,
        scale: f32,
    ) -> Option<&'a ID2D1Bitmap> {
        let Some(f) = frame.filter(|f| f.body.len() + f.shell.nav.len() >= 12 && height > 0.)
        else {
            *cache = None;
            return None;
        };
        let key = (
            f.rev,
            f.body.as_ptr() as usize,
            f.shell.nav.as_ptr() as usize,
            header.to_bits(),
            width.to_bits(),
            height.to_bits(),
            scale.to_bits(),
        );
        if cache.as_ref().is_none_or(|c| c.key != key) {
            // Release the previous page before allocating the next raster.
            *cache = None;
            let external = f.body.iter().chain(&f.shell.nav).any(|op| {
                matches!(
                    op,
                    crate::canvas::Op::Img(..) | crate::canvas::Op::Sprite(..)
                )
            });
            let image = if external {
                None
            } else {
                g.raster((width, height + HEAD + header), scale, |g| {
                    crate::canvas::draw(
                        g,
                        R::new(0., 0., width, HEAD),
                        1.,
                        scale,
                        &f.shell.nav,
                        |_, _| None,
                    );
                    crate::canvas::draw(
                        g,
                        R::new(0., HEAD + header, width, height),
                        1.,
                        scale,
                        &f.body,
                        |_, _| None,
                    );
                })
            };
            *cache = Some(Self { key, image });
        }
        cache.as_ref()?.image.as_ref()
    }
}
