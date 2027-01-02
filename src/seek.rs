//! 插件往应用面板的搜索里加结果：清单写 search=1 的 JS 插件，输入停顿后收到 search 事件，返回的几条画在应用下面。
//! 上一次的结果留到新的回来为止，边打字边算时不会一闪一闪；问过了还不回的，过一会儿清掉。
use crate::app::*;
use crate::gfx::*;
use crate::launcher::{AppsGeo, NavItem};
use crate::popup::*;
mod answer;
mod files;

/// 停下多久才去问，问了多久没回就不再留旧的
const REST: u32 = 120;
const STALE: u32 = 400;
/// 每个插件最多几条
pub const MOST: usize = 6;
const HEAD: f32 = 30.0;
const ROW: f32 = 46.0;

/// 同色背景用反差描边划出轮廓。明暗相反时提高底色浓度，避免文字被背后的窗口冲淡。
pub(crate) fn search_contrast(dark: bool, light_background: bool, alpha: &mut f32) -> C {
    let similar = dark != light_background;
    *alpha = alpha.max(if similar { 0.62 } else { 0.84 });
    rgba(if light_background { 0 } else { 0xffffff }, if similar { 0.33 } else { 0.15 })
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Found { pub text: String, pub sub: String, pub icon: u32, pub open: String, pub args: String, pub act: String, pub copy: String }
impl Found {
    fn click(&self, id: &str) -> Act {
        if !self.open.is_empty() { Act::Launch(self.open.clone(), self.args.clone()) } else if !self.act.is_empty() { Act::PlugAct(id.into(), self.act.clone()) } else if !self.copy.is_empty() { Act::Copy(self.copy.clone()) } else { Act::None }
    }
}
/// 一个插件给的：旧的（上一次搜索的）先留着
#[derive(Debug, Default)]
struct Got { at: usize, id: String, name: String, icon: u32, n: u32, list: Vec<Found> }
/// 正在搜什么、第几次问、已经收到的
#[derive(Debug, Default)]
pub struct Seek {
    q: String, n: u32, busy: bool, asked: bool, got: Vec<Got>, pub fresh: bool,
    engine: u8, worker: Option<files::Worker>, waiting: bool, unavailable: bool,
    spot: bool, answer: Option<Got>,
}

fn file_engine(view: u8, setting: u8, q: &str) -> u8 {
    if view == 6 && q.chars().nth(1).is_some() && !q.contains(['"', '*', '?', '<', '>', '|', ':', '\\', '/'])
        && !q.chars().any(char::is_control) { setting } else { 0 }
}

impl Seek {
    /// 输入变了没有；变成空的立刻全部丢掉。返回是不是要等一会儿去问
    fn typed(&mut self, q: &str) -> bool {
        if q == self.q { return false; }
        if q.is_empty() { self.clear(); return false; }
        (self.q, self.busy, self.asked) = (q.into(), true, false);
        self.got.retain(|g| !g.id.is_empty());
        self.waiting = self.engine != 0;
        self.unavailable = false;
        // 正在路上的旧结果不要了
        self.n = self.n.wrapping_add(1);
        self.answer = self.spot.then(|| answer::solve(q)).flatten().map(|value| {
            let (text, name) = match value {
                answer::Answer::Number(t) => (t, t!("ctl.calc")),
                answer::Answer::Quantity(t) => (t, t!("apps.convert")),
            };
            let item = Found { copy: text.clone(), text, sub: t!("apps.answer.copy").into(), ..Default::default() };
            Got { id: ":answer".into(), name: name.into(), icon: 0xE8EF, n: self.n, list: vec![item], ..Default::default() }
        });
        if self.answer.is_some() { self.waiting = false; }
        true
    }
    pub fn answer_action(&self) -> Option<Act> {
        let group = self.answer.as_ref()?;
        Some(group.list.first()?.click(&group.id))
    }
    /// n 不能倒退，否则迟到的会被当成新的
    pub fn clear(&mut self) {
        if !self.q.is_empty() || !self.got.is_empty() {
            *self = Seek { n: self.n.wrapping_add(1), worker: self.worker.take(), ..Default::default() };
        }
    }
    fn ask_files(&mut self, ui: isize) {
        if !self.waiting { return; }
        if self.worker.is_none() { self.worker = files::Worker::new(ui); }
        if !self.worker.as_ref().is_some_and(|w| w.send.send((self.n, self.engine, self.q.clone())).is_ok()) {
            self.worker = None;
            self.receive_files(self.n, None);
        }
    }
    fn receive_files(&mut self, n: u32, response: Option<Vec<Found>>) -> bool {
        if n != self.n || !self.waiting { return false; }
        self.waiting = false;
        self.unavailable = response.is_none();
        if let Some(list) = response.filter(|v| !v.is_empty()) {
            self.got.push(Got { at: usize::MAX, id: String::new(), name: t!("apps.files").into(), icon: 0xE8B7, n, list });
        }
        true
    }
    pub fn files_hint(&self) -> Option<&'static str> {
        if self.waiting { Some(t!("apps.files.wait")) }
        else if self.unavailable { Some(t!("apps.files.offline")) } else { None }
    }
    /// 收到一个插件的结果；过时的不要
    pub fn put(&mut self, n: u32, at: usize, p: &crate::plugin::Plugin, list: Vec<Found>) {
        if n != self.n || !self.asked { return; }
        let mut list = list;
        if p.search {
            // 第三方计算器仍可提供额外结果，只合并复制内容相同且没有其他操作的条目。
            if let Some(result) = self.answer.as_ref().and_then(|a| a.list.first()) {
                list.retain(|f| f.copy != result.copy || !f.open.is_empty() || !f.act.is_empty());
            }
            if let Some(old)=self.got.iter().find(|g|g.id==p.id && g.n==n) {
                for item in old.list.iter().filter(|f|p.ext.commands().any(|c|c.0==f.act)) {
                    if !list.iter().any(|l|l.act==item.act) {list.insert(0,item.clone());}
                }
                list.truncate(6);
            }
        }
        self.got.retain(|g| g.id != p.id);
        if !list.is_empty() { self.got.push(Got { at, id: p.id.clone(), name: p.name.clone(), icon: p.icon, n, list }); }
        // 位置固定，不随谁先回来变
        self.got.sort_by_key(|g| g.at);
        self.fresh = true;
    }
    fn old(&mut self) -> bool { let (n, k) = (self.n, self.got.len()); self.got.retain(|g| g.n == n); self.busy = false; self.got.len() != k }
}
/// 这个插件要搜什么：没写前缀就是全部；写了的只要「前缀 内容」里的内容
fn wants<'a>(key: &str, q: &'a str) -> Option<&'a str> {
    if key.is_empty() { return Some(q); }
    let (k, r) = q.split_once(char::is_whitespace)?;
    Some(r.trim()).filter(|r| !r.is_empty() && k.to_lowercase() == key)
}

impl crate::plugin::Host {
    pub fn seeks(&self) -> bool { self.list.iter().any(|p| p.on && !p.too_new() && (p.search || p.ext.commands().next().is_some())) }
    fn seek_ask(&mut self) {
        self.seek.asked = true;
        let query = self.seek.q.to_lowercase();
        for (at,p) in self.list.iter().enumerate().filter(|(_,p)|p.on && !p.too_new()) {
            let list:Vec<_> = p.ext.commands().filter(|(id,title)|format!("{} {title} {id}",p.name).to_lowercase().contains(&query))
                .take(6).map(|(id,title)|Found{text:title.clone(),act:id.clone(),..Default::default()}).collect();
            if !list.is_empty() {self.seek.put(self.seek.n,at,p,list);}
        }
        for p in self.list.iter().filter(|p| p.on && p.search) {
            let Some(q) = wants(&p.search_key, &self.seek.q) else { continue };
            self.live.event(&p.id, "search", &format!("{{\"q\":{},\"n\":{}}}", crate::live::quote(q), self.seek.n));
        }
    }
}

impl App {
    /// 聚焦直接在本机算出答案，文件索引和插件搜索仍然等输入停顿。
    pub fn seek_watch(&mut self) {
        let Some(p) = self.pop.as_ref().filter(|p| matches!(p.kind, Kind::Apps)) else { return };
        let q = if p.page.is_some() { "" } else { p.query.trim() };
        let cut = q.char_indices().nth(200);
        // 不把截断的长输入当成一条完整算式。
        let spot = self.view() == 6 && cut.is_none();
        let q = cut.map_or(q, |c| &q[..c.0]);
        let engine = file_engine(self.view(), self.cfg.apps_files, q);
        let providers = self.plugins.seeks();
        let s = &mut self.plugins.seek;
        if !spot && engine == 0 && !providers { return s.clear(); }
        if s.engine != engine || s.spot != spot {
            s.clear();
            s.engine = engine;
            s.spot = spot;
        }
        if s.typed(q) {
            if providers || s.waiting { self.timer(T_SEEK, REST); }
            else { s.old(); self.untimer(T_SEEK); }
        }
    }
    pub fn seek_tick(&mut self) {
        if !self.plugins.seek.busy { return self.untimer(T_SEEK); }
        if !self.plugins.seek.asked {
            self.plugins.seek_ask();
            self.plugins.seek.ask_files(self.ctl.0 as isize);
            self.seek_draw();
            return self.timer(T_SEEK, STALE);
        }
        self.untimer(T_SEEK);
        // 一直没回的不留了；还在等的「没找到」也该显示出来
        self.plugins.seek.old();
        self.seek_draw();
    }
    pub fn files_ready(&mut self) {
        let s = &mut self.plugins.seek;
        let Some((n, result)) = s.worker.as_ref().and_then(|w| w.results.try_iter().last()) else { return };
        if s.receive_files(n, result) { self.seek_draw(); }
    }
    pub fn seek_draw(&mut self) { self.on_pop(|a| if matches!(a.pop, Some(Popup { kind: Kind::Apps, .. })) { a.draw_pop(); }); }
    pub fn seek_close(&mut self) { self.plugins.seek.clear(); self.untimer(T_SEEK); }
    /// 没有应用时要不要先不说「没找到」：有插件的结果，或者还在等
    pub fn seek_quiet(&self) -> bool { self.plugins.seek.busy || self.plugins.seek.answer.is_some() || !self.plugins.seek.got.is_empty() }

    /// 画在应用下面，y 跟着往下走；(top, bot) 是可视区
    #[allow(clippy::too_many_arguments)]
    pub fn seek_rows(&self, g: &Gfx, p: &Popup, hits: &mut Vec<(R, Act)>, geo: &mut AppsGeo, area: (f32, f32), y: &mut f32, clip: (f32, f32)) {
        self.seek_groups(g, p, hits, geo, area, y, clip, &self.plugins.seek.got);
    }
    #[allow(clippy::too_many_arguments)]
    pub fn seek_answer(&self, g: &Gfx, p: &Popup, hits: &mut Vec<(R, Act)>, geo: &mut AppsGeo, area: (f32, f32), y: &mut f32, clip: (f32, f32)) {
        self.seek_groups(g, p, hits, geo, area, y, clip, self.plugins.seek.answer.as_slice());
    }
    #[allow(clippy::too_many_arguments)]
    fn seek_groups(&self, g: &Gfx, p: &Popup, hits: &mut Vec<(R, Act)>, geo: &mut AppsGeo, (x0, w): (f32, f32), y: &mut f32, (top, bot): (f32, f32), groups: &[Got]) {
        for s in groups {
            if g.dry.get() { *y += HEAD + ROW * s.list.len() as f32 + 6.0; continue; }
            if *y + HEAD > top && *y < bot { g.text(&s.name, R::new(x0 + 6.0, *y, w - 12.0, HEAD), 13.0, true, Al::L, g.fg()); }
            *y += HEAD;
            for (i, f) in s.list.iter().enumerate() {
                let r = R::new(x0, *y, w, ROW);
                *y += ROW;
                // 上一次搜索的只是先留着，按回车不能拿它当这次的
                let act = if s.n == self.plugins.seek.n { f.click(&s.id) } else { Act::None };
                let first = geo.nav.is_empty();
                let yt = r.y + p.scroll - top;
                geo.nav.push(NavItem { x: r.x + r.w * 0.5, y_top: yt, y_bot: yt + ROW, act: act.clone() });
                if r.y + r.h < top || r.y > bot { continue; }
                let hot = p.mouse.1 >= top && p.mouse.1 < bot && r.has(p.mouse.0, p.mouse.1);
                let kb = p.sel == geo.nav.len() || p.sel == 0 && first;
                let q = self.app_lift(g, &format!("{}:{i}", s.id), r, R::new(r.x + 10.0, r.y + 8.0, 30.0, 30.0), 9.0, hot || kb);
                if kb { g.stroke(r.inset(3.0), 9.0, g.accent, 1.5); }
                g.fill(q, q.w * 0.23, g.card());
                g.glyph(if f.icon != 0 { f.icon } else if s.icon != 0 { s.icon } else { 0xE721 }, q, q.w * 0.5, g.accent);
                let (x, tw) = (r.x + 50.0, r.w - 60.0);
                if f.sub.is_empty() { g.text(&f.text, R::new(x, r.y, tw, r.h), 12.5, false, Al::L, g.fg()); }
                else {
                    g.text(&f.text, R::new(x, r.y + 5.0, tw, 19.0), 12.5, false, Al::L, g.fg());
                    g.text(&f.sub, R::new(x, r.y + 23.0, tw, 16.0), 11.0, false, Al::L, g.fg2());
                }
                let t = r.y.max(top);
                if !matches!(act, Act::None) { hits.push((R::new(r.x, t, r.w, (r.y + r.h).min(bot) - t), act)); }
            }
            *y += 6.0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::Plugin;
    #[test]
    fn search_keeps_high_opacity_and_outlines_matching_backgrounds() {
        let mut alpha = 0.2;
        let light = search_contrast(false, true, &mut alpha);
        assert!(alpha >= 0.6 && light.r == 0.);
        let contrast = search_contrast(false, false, &mut alpha);
        assert!(alpha >= 0.8 && light.a > contrast.a);
        alpha = 0.95;
        let dark = search_contrast(true, false, &mut alpha);
        assert!(dark.r == 1. && alpha == 0.95);
    }
    #[test]
    fn instant_answer_precedes_plugin_results_and_expires_on_edit() {
        let mut s = Seek { engine: 1, spot: true, ..Default::default() };
        assert!(s.typed("1+2") && !s.waiting);
        assert!(matches!(s.answer_action(), Some(Act::Copy(v)) if v == "3"));
        s.asked = true;
        let p = crate::plugin::test_plugin("extra", "search=1\njs=main.js");
        let found = |t: &str| Found { copy: t.into(), text: t.into(), ..Default::default() };
        s.put(s.n, 0, &p, vec![found("3"), found("0x03")]);
        assert_eq!(s.got[0].list, [found("0x03")]);
        assert!(s.typed("apps") && s.waiting && s.answer_action().is_none());
        assert!(s.typed("1 km to m"));
        assert!(matches!(s.answer_action(), Some(Act::Copy(v)) if v == "1000 m"));
        s.clear();
        assert!(s.typed("1+2") && s.answer_action().is_none());
    }
    #[test]
    fn files_are_scoped_to_spotlight_and_latest_query() {
        assert_eq!(file_engine(6, 1, "文档"), 1);
        for q in ["", "a", "https://site", "*", "a\nb", r"C:\"] { assert_eq!(file_engine(6, 1, q), 0); }
        assert_eq!(file_engine(2, 1, "mail"), 0);
        assert_eq!(file_engine(6, 0, "mail"), 0);
        let mut s = Seek { engine: 1, ..Default::default() };
        s.typed("abc");
        let n = s.n;
        s.typed("abcd");
        assert!(!s.receive_files(n, None));
        assert!(s.receive_files(s.n, Some(vec![Found::default()])));
        assert_eq!(s.got.len(), 1);
        s.typed("abcde");
        assert!(s.got.is_empty());
        let n = s.n;
        s.clear();
        assert!(!s.receive_files(n, Some(vec![Found::default()])));
    }
    #[test]
    fn prefix() {
        assert_eq!((wants("", "wx"), wants("tr", "TR  你好 吗"), wants("tr", "tr"), wants("tr", "tr "), wants("tr", "trx a")), (Some("wx"), Some("你好 吗"), None, None, None));
    }
    #[test]
    fn rounds() {
        let p = |id: &str| { let mut p = Plugin::default(); p.id = id.into(); p };
        let f = |t: &str| vec![Found { text: t.into(), ..Default::default() }];
        let show = |s: &Seek| s.got.iter().map(|g| format!("{}{}", g.id, g.list[0].text)).collect::<Vec<_>>().join(",");
        let mut s = Seek::default();
        assert!(!s.typed("") && s.typed("1") && !s.typed("1"));
        let n = s.n;
        // 还没问就到的不可能是这次的
        s.put(n, 0, &p("a"), f("早"));
        assert_eq!(show(&s), "");
        s.asked = true;
        s.put(n, 1, &p("b"), f("1"));
        s.put(n, 0, &p("a"), f("1"));
        assert_eq!(show(&s), "a1,b1");
        // 接着输入：旧的先留着，迟到的不要，新的换上，没回的到时清掉
        assert!(s.typed("12") && s.busy);
        s.asked = true;
        s.put(n, 0, &p("a"), f("迟"));
        s.put(s.n, 0, &p("a"), f("2"));
        assert_eq!(show(&s), "a2,b1");
        assert!(s.old() && !s.busy);
        assert_eq!(show(&s), "a2");
        // 空的回答是没有结果；清空输入后旧的编号不再有效
        s.put(s.n, 0, &p("a"), vec![]);
        assert_eq!(show(&s), "");
        let n = s.n;
        s.typed("");
        assert!(s.q.is_empty() && s.n != n && s.typed("12"));
    }
    #[test]
    fn clicking() {
        let f = Found { act: "a".into(), copy: "c".into(), ..Default::default() };
        assert!(matches!(f.click("x"), Act::PlugAct(i, a) if i == "x" && a == "a"));
        assert!(matches!(Found { act: String::new(), ..f.clone() }.click("x"), Act::Copy(c) if c == "c"));
        assert!(matches!(Found { open: ":lock".into(), ..f }.click("x"), Act::Launch(..)) && matches!(Found::default().click("x"), Act::None));
    }
}
