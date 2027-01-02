//! 控制中心的外接显示器。DDC/CI 操作可能阻塞数百毫秒，只在打开面板时探测。
//! 操作系统的物理显示器句柄不跨线程、不缓存，热插拔后旧滑块失效。
use std::collections::VecDeque;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

const CACHE: Duration = Duration::from_secs(8);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Target { generation: u64, mon: isize, slot: usize }

#[derive(Clone)]
pub struct Display {
    pub target: Target,
    pub name: String,
    pub level: f32,
    min: u32,
    max: u32,
}

fn level(min: u32, value: u32, max: u32) -> Option<f32> {
    (min < max && (min..=max).contains(&value)).then(|| (value - min) as f32 / (max - min) as f32)
}

impl Display {
    fn value(&self) -> u32 {
        self.min + ((self.max - self.min) as f64 * self.level.clamp(0.0, 1.0) as f64).round() as u32
    }
}

struct Monitors(Vec<PHYSICAL_MONITOR>);
impl Drop for Monitors {
    fn drop(&mut self) { unsafe { let _ = DestroyPhysicalMonitors(&self.0); } }
}

fn physical(mon: isize) -> Option<Monitors> {
    let m = HMONITOR(mon as _);
    let mut n = 0;
    unsafe {
        GetNumberOfPhysicalMonitorsFromHMONITOR(m, &mut n).ok()?;
        if !(1..=64).contains(&n) { return None; }
        let mut items = vec![PHYSICAL_MONITOR::default(); n as usize];
        GetPhysicalMonitorsFromHMONITOR(m, &mut items).ok()?;
        Some(Monitors(items))
    }
}

fn name(m: &PHYSICAL_MONITOR) -> String {
    let text = m.szPhysicalMonitorDescription;
    String::from_utf16_lossy(&text[..text.iter().position(|c| *c == 0).unwrap_or(text.len())]).trim().to_owned()
}

fn read(m: &PHYSICAL_MONITOR, target: Target) -> Option<Display> {
    let (mut min, mut value, mut max) = (0, 0, 0);
    if unsafe { GetMonitorBrightness(m.hPhysicalMonitor, &mut min, &mut value, &mut max) } == 0 { return None; }
    Some(Display { target, name: name(m), min, max, level: level(min, value, max)? })
}

fn scan(generation: u64) -> Vec<Display> {
    let mut found = vec![];
    for screen in crate::view::displays() {
        if crate::display_power::off() { break; }
        let Some(items) = physical(screen.mon) else { continue };
        for (slot, m) in items.0.iter().enumerate() {
            let target = Target { generation, mon: screen.mon, slot };
            if let Some(d) = read(m, target) { found.push(d); }
        }
    }
    found
}

fn write(d: &Display) -> bool {
    if crate::display_power::off() { return false; }
    let Some(items) = physical(d.target.mon) else { return false };
    let Some(m) = items.0.get(d.target.slot) else { return false };
    if name(m) != d.name || STATE.lock().unwrap().generation != d.target.generation { return false; }
    unsafe { SetMonitorBrightness(m.hPhysicalMonitor, d.value()) != 0 }
}

#[derive(Default)]
struct State {
    generation: u64,
    displays: Vec<Display>,
    checked: Option<Instant>,
    pending: VecDeque<Target>,
    running: bool,
    refresh: bool,
}
static STATE: LazyLock<Mutex<State>> = LazyLock::new(Default::default);

impl State {
    // 合并同一块屏连续拖动的写入，同时保留其他屏最后一次操作。
    fn queue(&mut self, target: Target, value: f32) -> bool {
        let Some(d) = self.displays.iter_mut().find(|d| d.target == target) else { return false };
        let before = d.value();
        d.level = value.clamp(0.0, 1.0);
        if before == d.value() { return false; }
        if !self.pending.contains(&target) { self.pending.push_back(target); }
        true
    }
    fn begin(&mut self, ui: isize) {
        if self.running { return; }
        self.running = true;
        if std::thread::Builder::new().stack_size(512 * 1024).spawn(move || worker(ui)).is_err() {
            self.running = false;
            self.refresh = false;
            self.checked = None;
            self.pending.clear();
            self.displays.clear();
        }
    }
    fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.pending.clear();
        self.displays.clear();
        self.checked = None;
        self.refresh = false;
    }
}

pub fn invalidate() { STATE.lock().unwrap().invalidate(); }

pub fn refresh(ui: HWND) {
    if crate::display_power::off() { return; }
    let mut state = STATE.lock().unwrap();
    if state.checked.is_some_and(|at| at.elapsed() < CACHE) || state.refresh { return; }
    state.refresh = true;
    state.begin(ui.0 as isize);
}

pub fn snapshot() -> (Vec<Display>, bool) {
    let state = STATE.lock().unwrap();
    (state.displays.clone(), state.refresh)
}

pub fn change(ui: HWND, target: Target, value: f32) {
    let mut state = STATE.lock().unwrap();
    if state.queue(target, value) { state.begin(ui.0 as isize); }
}

fn worker(ui: isize) {
    loop {
        let mut state = STATE.lock().unwrap();
        if let Some(target) = state.pending.pop_front() {
            let Some(d) = state.displays.iter().find(|d| d.target == target).cloned() else { continue };
            drop(state);
            if write(&d) { continue; }
            // 设备断开或写入失败时撤掉失效滑块，下次打开重新检测。
            let mut state = STATE.lock().unwrap();
            state.displays.retain(|d| d.target != target);
            state.checked = None;
        } else if state.refresh {
            let generation = state.generation;
            drop(state);
            let found = scan(generation);
            let mut state = STATE.lock().unwrap();
            if generation != state.generation { continue; }
            // 探测期间可能正在拖动旧滑块，先写入再读回，避免读数覆盖最新操作。
            if !state.pending.is_empty() { continue; }
            state.displays = found;
            state.checked = Some(Instant::now());
            state.refresh = false;
        } else {
            state.running = false;
            return;
        }
        unsafe { let _ = PostMessageW(Some(HWND(ui as _)), crate::WM_NOTE, WPARAM(crate::NOTE_INFO), LPARAM(0)); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// cargo test --locked --offline live_brightness_read_only -- --ignored --nocapture
    #[test]
    #[ignore = "仅查询本机显示器的名称、亮度与可调范围，不写入设备"]
    fn live_brightness_read_only() {
        match crate::sys::brightness() {
            Some(v) => println!("内屏 LCD 可读，当前 {:.0}%", v * 100.0),
            None => println!("未检测到可读的内屏 LCD 接口"),
        }
        let screens = crate::view::displays();
        println!("检测到 {} 块逻辑屏幕", screens.len());
        for (index, screen) in screens.iter().enumerate() {
            let r = screen.rect;
            let label = format!("屏幕 {} {}×{} {}", index + 1, r.right - r.left, r.bottom - r.top,
                if screen.primary { "主屏" } else { "副屏" });
            let Some(items) = physical(screen.mon) else {
                println!("{label} 未获得物理显示器，DDC/CI 不可用");
                continue;
            };
            for (slot, m) in items.0.iter().enumerate() {
                let target = Target { generation: 0, mon: screen.mon, slot };
                let title = format!("{label} 第 {} 个物理显示器 [{}]", slot + 1, name(m));
                match read(m, target) {
                    Some(d) => println!("{title} DDC/CI 可读，范围 {}–{}，当前 {} ({:.0}%)", d.min, d.max, d.value(), d.level * 100.0),
                    None => println!("{title} DDC/CI 亮度不可读或范围无效"),
                }
            }
        }
    }

    fn display(slot: usize) -> Display {
        Display { target: Target { generation: 0, mon: 7, slot }, name: String::new(), level: 0.5, min: 10, max: 210 }
    }
    #[test]
    fn respects_real_ddc_range_and_rejects_invalid_readings() {
        assert_eq!(level(10, 110, 210), Some(0.5));
        assert_eq!(level(0, 0, 0), None);
        assert_eq!(level(100, 50, 10), None);
        assert_eq!(level(10, 9, 100), None);
        assert_eq!(level(10, 101, 100), None);
        let mut d = display(0);
        assert_eq!(d.value(), 110);
        d.level = -1.0;
        assert_eq!(d.value(), 10);
        d.level = 1.5;
        assert_eq!(d.value(), 210);
    }
    #[test]
    fn coalesces_per_screen_and_discards_stale_sliders() {
        let mut s = State { displays: vec![display(0), display(1)], ..Default::default() };
        let (a, b) = (s.displays[0].target, s.displays[1].target);
        assert!(!s.queue(a, 0.5));
        assert!(s.queue(a, 0.25) && s.queue(b, 0.75) && s.queue(a, 1.0));
        assert_eq!(s.pending, [a, b]);
        assert_eq!((s.displays[0].value(), s.displays[1].value()), (210, 160));
        s.invalidate();
        let mut replacement = display(0);
        replacement.target.generation = s.generation;
        s.displays.push(replacement);
        assert!(s.pending.is_empty() && !s.queue(a, 0.0));
        assert_eq!(s.displays[0].value(), 110);
    }
}
