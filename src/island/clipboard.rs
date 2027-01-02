//! In-memory filters shared by the page projection, native images and Win+V slots.
use super::*;

#[derive(Default)]
pub(super) struct Filter {
    pub category: u8,
    pub query: String,
    pub confirm: Option<Instant>,
    previous: Option<isize>,
    high: Option<u16>,
}

impl Filter {
    pub(super) fn editing(&self) -> bool { self.previous.is_some() }

    pub(super) fn expire_confirmation(&mut self) -> bool {
        if self.confirm.is_some_and(|at| at.elapsed().as_secs() >= 5) {
            self.confirm = None;
            return true;
        }
        false
    }

    fn push(&mut self, unit: u16) -> bool {
        let high = self.high.take();
        if (0xd800..=0xdbff).contains(&unit) {
            self.high = Some(unit);
            return false;
        }
        let c = if let Some(hi) = high.filter(|_| (0xdc00..=0xdfff).contains(&unit)) {
            char::decode_utf16([hi, unit]).next().and_then(Result::ok)
        } else { char::from_u32(unit.into()) };
        if let Some(c) = c.filter(|c| !c.is_control() && self.query.chars().count() < 64) {
            self.query.push(c);
            return true;
        }
        false
    }

    // The provider only lays out the control. It never receives the search string.
    pub(super) fn draw(&self, g: &Gfx, rect: R, ink: C, accent: C) {
        if self.editing() { g.stroke(rect.inset(0.5), 10., accent, 1.); }
        if self.query.is_empty() && !self.editing() { return; }
        let width = (rect.w - 45.).max(1.);
        let mut label = self.query.as_str();
        while !label.is_empty() && g.width(label, 12., false) > width {
            label = &label[label.chars().next().unwrap().len_utf8()..];
        }
        let x = rect.x + 23.;
        g.text(label, R::new(x, rect.y, width, rect.h), 12., false, Al::L, ink);
        if self.editing() {
            g.fill(R::new(x + g.width(label, 12., false), rect.y + 6., 1., (rect.h-12.).max(1.)), 0., accent);
        }
    }
}

impl Clip {
    pub(super) fn from_files(paths: Vec<String>, order: u64) -> Self {
        let mut clip = Self::new_ordered(base_name(&paths[0]), order);
        clip.kind = Kind::Text;
        clip.files = paths;
        clip
    }

    fn matches_filter(&self, category: u8, query: &str) -> bool {
        let ok = match category {
            0 => true,
            1 => self.image.is_none() && self.files.is_empty(),
            2 => self.image.is_some(),
            3 => !self.files.is_empty(),
            4 => self.pin,
            _ => false,
        };
        ok && (query.is_empty() || self.text.to_lowercase().contains(query)
            || self.files.iter().skip(1).any(|p| base_name(p).to_lowercase().contains(query)))
    }
}

impl Isle {
    pub(super) fn filtered_clips(&self) -> Vec<usize> {
        let query = self.clip_filter.query.trim().to_lowercase();
        self.clips.iter().enumerate().filter_map(|(k, c)|
            c.matches_filter(self.clip_filter.category, &query).then_some(k)).collect()
    }

    pub(super) fn clip_page(&self) -> (Vec<usize>, usize, usize) {
        let all = self.filtered_clips();
        let (range, at, total) = smart::leaf(all.len(), CLIP_PAGE, self.leaf);
        (all[range].to_vec(), at, total)
    }

    pub(super) fn remember_clip_page(&mut self, rev: u64) {
        if self.clip_snapshots.back().is_some_and(|page| page.rev == rev) { return; }
        let (page, _, _) = self.clip_page();
        let mut ids = [0; CLIP_PAGE];
        let mut indices = [0; CLIP_PAGE];
        indices[..page.len()].copy_from_slice(&page);
        for (slot, &k) in page.iter().enumerate() { ids[slot] = self.clips[k].id; }
        push_clip_snapshot(&mut self.clip_snapshots, ClipPageSnapshot { rev, ids, indices, count: page.len() });
    }

    // Validate both the original index and its ID, even when two visible entries traded places.
    pub(super) fn page_clip(&self, k: usize) -> Option<&Clip> {
        let clip = self.clips.get(k)?;
        let page = self.clip_snapshots.back()?;
        let slot = page.indices[..page.count].iter().position(|&i| i == k)?;
        (page.ids[slot] == clip.id).then_some(clip)
    }

    pub(super) fn can_clear_matching(&self) -> bool {
        self.filtered_clips().iter().any(|&k| !self.clips[k].pin)
    }

    pub(super) fn clear_matching_target(&self) -> Option<u64> {
        let ids: Vec<_> = self.filtered_clips().into_iter().filter_map(|k| {
            let c = &self.clips[k];
            (!c.pin).then_some(c.id)
        }).collect();
        (!ids.is_empty()).then(|| hash_press_key(ids))
    }

    // Filtered clear spans all result pages but never affects nonmatching history.
    pub(super) fn clear_matching(&mut self) -> bool {
        if self.clip_filter.expire_confirmation() || self.clip_filter.confirm.take().is_none() {
            return false;
        }
        let query = self.clip_filter.query.trim().to_lowercase();
        let category = self.clip_filter.category;
        if self.retain_clips(|c| c.pin || !c.matches_filter(category, &query)) == 0 { return false; }
        self.clip_snapshots.clear();
        self.rendered_clips = None;
        true
    }
}

impl App {
    pub(super) fn hist_files_on(&self) -> bool {
        self.isle_clips_available() && self.feat("hist_files")
            && self.plugins.isle().is_some_and(|p| p.may("files"))
    }

    pub(super) fn replay_files(&mut self, files: Vec<String>, paste: Option<tasks::PasteTarget>) {
        if !self.hist_files_on() { return; }
        let Some(seq) = tasks::copy_files_seq(&files, true) else {
            self.isle.again = Some(ClipRetry::Files(files));
            return self.isle_failed(Do::Again);
        };
        if self.isle.win_v_mode { self.close_win_v_clips(); }
        if let Some(target) = paste { tasks::send_paste_to(target, seq, self.ctl); }
        else { self.say(0xE8C8, GREEN, &t!("island.files.copied", files.len()), ""); }
    }

    pub(super) fn filter_changed(&mut self) {
        self.isle.leaf = 0;
        self.isle.win_v_pending_pick = None;
        self.invalidate_clip_hits();
        if let Some(i) = &mut self.island { i.wheel = None; }
        self.isle_preview_hide();
    }

    pub(super) fn reset_clip_filter(&mut self) {
        self.finish_clip_search();
        self.isle.clip_filter = Filter::default();
    }

    pub(super) fn begin_clip_search(&mut self) {
        use windows::Win32::UI::Input::Ime::*;
        if self.isle.clip_filter.editing() || !self.isle_clips_available() || self.stage().0 != A::Clips { return; }
        let Some(i) = self.island.as_ref().filter(|i| i.open) else { return };
        let Some((q, _)) = i.hits.iter().find(|h| h.1 == Do::ClipSearch) else { return };
        let h = i.surf.hwnd;
        let pt = POINT { x: ((q.x+24.) * self.scale) as i32, y: ((q.y+q.h) * self.scale) as i32 };
        // Search needs ordinary typing, including digits. Retire the Win+V target before taking focus.
        self.end_clips_session_keep_open();
        unsafe {
            let prev = GetForegroundWindow();
            if !cfg!(feature = "shot") {
                let _ = SetForegroundWindow(h);
                if GetForegroundWindow() != h { self.island_update(); return; }
                let _ = SetFocus(Some(h));
                let _ = ImmAssociateContextEx(h, Default::default(), IACE_DEFAULT);
                let ime = ImmGetContext(h);
                if !ime.0.is_null() {
                    let _ = ImmSetCompositionWindow(ime, &COMPOSITIONFORM { dwStyle: CFS_POINT, ptCurrentPos: pt, ..Default::default() });
                    let _ = ImmSetCandidateWindow(ime, &CANDIDATEFORM { dwStyle: CFS_CANDIDATEPOS, ptCurrentPos: pt, ..Default::default() });
                    let _ = ImmReleaseContext(h, ime);
                }
            }
            self.isle.clip_filter.previous = Some(prev.0 as isize);
        }
        self.island_update();
    }

    pub(super) fn finish_clip_search(&mut self) {
        let Some(to) = self.isle.clip_filter.previous.take() else { return };
        self.isle.clip_filter.high = None;
        if let Some(i) = &self.island {
            if !cfg!(feature = "shot") && to != 0 && unsafe { GetForegroundWindow() } == i.surf.hwnd {
                unsafe { let _ = SetForegroundWindow(tasks::hw(to)); }
            }
            if i.open && i.mouse.is_none() { self.timer(T_ISLE, i.motion.leave); }
        }
    }

    pub(crate) fn clip_search_blur(&mut self) {
        if !self.isle.clip_filter.editing() { return; }
        // A click outside belongs to its destination. Never reactivate the old foreground app here.
        self.isle.clip_filter.previous = Some(0);
        self.finish_clip_search();
        self.island_update();
    }

    pub(crate) fn clip_search_char(&mut self, c: u16) {
        if self.isle.clip_filter.editing() && self.isle.clip_filter.push(c) {
            self.filter_changed();
            self.island_update();
        }
    }

    pub(crate) fn clip_search_key(&mut self, key: u16) {
        if !self.isle.clip_filter.editing() { return; }
        match VIRTUAL_KEY(key) {
            VK_ESCAPE => { self.isle.clip_filter.query.clear(); self.finish_clip_search(); }
            VK_RETURN => { self.finish_clip_search(); self.island_update(); return; }
            VK_BACK => { self.isle.clip_filter.query.pop(); }
            VK_DELETE => self.isle.clip_filter.query.clear(),
            _ => return,
        }
        self.filter_changed();
        self.island_update();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_preserves_original_slots_and_searches_names_only() {
        let mut s = Isle::default();
        s.clips = (0..15).map(|i| Clip::new(format!("item {i}"))).collect();
        for i in (0..15).step_by(2) { s.clips[i].pin = true; }
        s.clip_filter.category = 4;
        assert_eq!(s.clip_page(), (vec![0, 2, 4, 6, 8, 10], 0, 2));
        assert_eq!(s.leaf_target(A::Clips, -1), 0);
        s.leaf = s.leaf_target(A::Clips, 3);
        assert_eq!(s.leaf, 1);
        assert_eq!(s.clip_page(), (vec![12, 14], 1, 2));
        assert_eq!(s.leaf_target(A::Clips, -3), 0);
        assert_eq!(s.leaf_target(A::Clips, 1), 1);
        s.clips.push(Clip::from_files(vec![r"C:\private\a.txt".into(), r"D:\秘密\样例.PDF".into()], 16));
        s.clip_filter.category = 3;
        s.clip_filter.query = "样例.pdf".into();
        assert_eq!(s.clip_page(), (vec![15], 0, 1));
        s.clip_filter.query = "private".into();
        assert_eq!(s.clip_page(), (vec![], 0, 1));
        assert_eq!(s.leaf_target(A::Clips, -1), 0);
        assert_eq!(s.leaf_target(A::Clips, 1), 0);
    }

    #[test]
    fn confirm_only_removes_matching_unpinned_items_before_timeout() {
        let mut s = Isle::default();
        s.clips = ["pin match", "match", "other"].map(|x| Clip::new(x.into())).into();
        s.clips[0].pin = true;
        s.clip_filter.query = "match".into();
        assert!(s.can_clear_matching());
        assert!(!s.clear_matching());
        s.clip_filter.confirm = Some(Instant::now() - std::time::Duration::from_secs(6));
        assert!(!s.clear_matching());
        assert_eq!(s.clips.len(), 3);
        s.clip_filter.confirm = Some(Instant::now());
        assert!(s.clear_matching());
        assert_eq!(s.clips.len(), 2);
        assert!(s.clips[0].pin);
        assert_eq!(s.clips[1].text, "other");
        assert!(!s.can_clear_matching());
        assert!(!s.clear_matching());
    }

    #[test]
    fn filtered_clear_keeps_unrelated_image_copy_and_only_matching_file_retry() {
        let paths = vec![String::from(r"C:\demo\report.pdf")];
        let image = Clip::from_image(tasks::ClipImg {
            hash: 1, w: 1, h: 1, png: std::sync::Arc::new(vec![1, 2, 3]), thumb_w: 1, thumb_h: 1,
            thumb_px: std::sync::Arc::new(vec![0; 4]),
        });
        let mut s = Isle {
            image_copy: Some((image.id, 42)), clips: vec![image, Clip::from_files(paths.clone(), 2),
                Clip::new("report.pdf".into())],
            again: Some(ClipRetry::Files(paths.clone())), ..Default::default()
        };
        s.clip_filter.category = 1;
        s.clip_filter.confirm = Some(Instant::now());
        assert!(s.clear_matching());
        assert_eq!(s.retained_image_copy(), Some(42));
        assert!(matches!(&s.again, Some(ClipRetry::Files(files)) if *files == paths));
        s.clip_filter.category = 3;
        s.clip_filter.confirm = Some(Instant::now());
        assert!(s.clear_matching());
        assert!(s.again.is_none());
        assert_eq!(s.retained_image_copy(), Some(42));
        s.clip_filter.category = 2;
        s.clip_filter.confirm = Some(Instant::now());
        assert!(s.clear_matching());
        assert_eq!(s.retained_image_copy(), None);
    }

    #[test]
    fn text_and_equal_filenames_are_distinct_from_file_groups() {
        let mut clips = vec![Clip::new_ordered("a.txt".into(), 1)];
        for (i, path) in [r"C:\a.txt", r"D:\a.txt", r"C:\a.txt"].iter().enumerate() {
            push_clip(&mut clips, Clip::from_files(vec![path.to_string()], i as u64 + 2));
        }
        assert_eq!(clips.len(), 3);
        let mut filter = Filter::default();
        for unit in "图📄".encode_utf16() { filter.push(unit); }
        assert_eq!(filter.query, "图📄");
    }
}
