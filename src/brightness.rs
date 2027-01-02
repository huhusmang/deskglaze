//! 控制中心的外接显示器。DDC/CI 操作可能阻塞数百毫秒，只在打开面板时探测。
//! 操作系统的物理显示器句柄不跨线程、不缓存，热插拔后旧滑块失效。
use std::collections::VecDeque;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::{EnumDisplayDevicesW, GetMonitorInfoW, DISPLAY_DEVICEW, HMONITOR, MONITORINFOEXW};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

const CACHE: Duration = Duration::from_secs(8);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Target { generation: u64, mon: isize, slot: usize }

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Channel { Brightness, Vcp }

#[derive(Clone)]
pub struct Display {
    pub target: Target,
    pub name: String,
    pub level: f32,
    channel: Channel,
    // 友好名可能来自 EDID，写入前按设备路径和原始描述核对，不能拿显示名做匹配。
    path: String,
    description: String,
    external: bool,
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

fn text(w: &[u16]) -> String {
    String::from_utf16_lossy(&w[..w.iter().position(|c| *c == 0).unwrap_or(w.len())]).trim().to_owned()
}

fn name(m: &PHYSICAL_MONITOR) -> String {
    let description = m.szPhysicalMonitorDescription;
    text(&description)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Port {
    Internal,
    External,
    Virtual,
    #[default]
    Unknown,
}
fn port(link: DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY) -> Port {
    match link {
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS
        | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED => Port::Internal,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_MIRACAST | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL => Port::Virtual,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_OTHER => Port::Unknown,
        _ => Port::External,
    }
}

struct Output { path: String, name: String, port: Port }

// 以 EnumDisplayDevices 返回的设备接口路径匹配活动输出。主屏也可以是外接屏。
fn outputs() -> Vec<Output> {
    let mut found = Vec::new();
    for _ in 0..2 {
        let flags = QDC_ONLY_ACTIVE_PATHS;
        let (mut count, mut modes) = (0, 0);
        if unsafe { GetDisplayConfigBufferSizes(flags, &mut count, &mut modes) } != ERROR_SUCCESS
            || !(1..=256).contains(&count) || !(1..=1024).contains(&modes) { break; }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); count as usize];
        let mut data = vec![DISPLAYCONFIG_MODE_INFO::default(); modes as usize];
        match unsafe { QueryDisplayConfig(flags, &mut count, paths.as_mut_ptr(), &mut modes, data.as_mut_ptr(), None) } {
            ERROR_INSUFFICIENT_BUFFER => continue, // 枚举时刚插拔了显示器
            ERROR_SUCCESS => {}
            _ => break,
        }
        for p in paths.into_iter().take(count as usize) {
            let mut info = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
            info.header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME, size: size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                adapterId: p.targetInfo.adapterId, id: p.targetInfo.id,
            };
            if unsafe { DisplayConfigGetDeviceInfo(&mut info.header) } != 0 { continue; }
            let path = text(&info.monitorDevicePath);
            if !path.is_empty() {
                found.push(Output { path, name: text(&info.monitorFriendlyDeviceName), port: port(p.targetInfo.outputTechnology) });
            }
        }
        break;
    }
    found
}

fn device_path(mon: isize, slot: usize) -> Option<String> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    let mut device = DISPLAY_DEVICEW { cb: size_of::<DISPLAY_DEVICEW>() as u32, ..Default::default() };
    unsafe {
        if !GetMonitorInfoW(HMONITOR(mon as _), &mut info as *mut _ as _).as_bool() { return None; }
        if !EnumDisplayDevicesW(windows::core::PCWSTR(info.szDevice.as_ptr()), slot as u32, &mut device, 1).as_bool() { return None; }
    }
    let path = text(&device.DeviceID);
    (!path.is_empty()).then_some(path)
}

const LUMINANCE: u8 = 0x10;
fn high(m: &PHYSICAL_MONITOR) -> Result<(u32, u32, u32), u32> {
    let (mut min, mut value, mut max) = (0, 0, 0);
    if unsafe { GetMonitorBrightness(m.hPhysicalMonitor, &mut min, &mut value, &mut max) } == 0 {
        return Err(unsafe { windows::Win32::Foundation::GetLastError() }.0);
    }
    Ok((min, value, max))
}
fn vcp(m: &PHYSICAL_MONITOR) -> Result<(MC_VCP_CODE_TYPE, u32, u32), u32> {
    let (mut kind, mut value, mut max) = (MC_MOMENTARY, 0, 0);
    if unsafe { GetVCPFeatureAndVCPFeatureReply(m.hPhysicalMonitor, LUMINANCE, Some(&mut kind), &mut value, Some(&mut max)) } == 0 {
        return Err(unsafe { windows::Win32::Foundation::GetLastError() }.0);
    }
    Ok((kind, value, max))
}

// 高层接口不可用或量程异常时才尝试 0x10。瞬时命令、非法量程不能当作可调亮度。
fn reading(high: Option<(u32, u32, u32)>, fallback: impl FnOnce() -> Option<(MC_VCP_CODE_TYPE, u32, u32)>)
    -> Option<(Channel, u32, u32, f32)>
{
    if let Some((min, value, max)) = high {
        if let Some(v) = level(min, value, max) { return Some((Channel::Brightness, min, max, v)); }
    }
    let (kind, value, max) = fallback()?;
    if kind != MC_SET_PARAMETER || max > u16::MAX as u32 { return None; }
    Some((Channel::Vcp, 0, max, level(0, value, max)?))
}

#[derive(Default)]
struct Scan {
    displays: Vec<Display>,
    unavailable: Vec<String>,
}
impl Scan {
    fn add(&mut self, target: Target, path: String, port: Port, friendly: &str, m: Option<&PHYSICAL_MONITOR>) {
        if matches!(port, Port::Internal | Port::Virtual) { return; }
        let description = m.map(name).unwrap_or_default();
        let name = if !friendly.is_empty() { friendly.to_owned() }
            else if description.eq_ignore_ascii_case("Generic PnP Monitor") { String::new() }
            else { description.clone() };
        let Some((channel, min, max, level)) = m.and_then(|m| reading(high(m).ok(), || vcp(m).ok())) else {
            // 内屏由 LCD 接口处理。未识别的单屏也可能是内屏，不额外重复提示。
            if port == Port::External { self.unavailable.push(name); }
            return;
        };
        self.displays.push(Display { target, name, channel, path, description, external: port == Port::External, min, max, level });
    }
}

fn scan(generation: u64) -> Scan {
    let mut found = Scan::default();
    let outputs = outputs();
    for screen in crate::view::displays() {
        if crate::display_power::off() { break; }
        let items = physical(screen.mon);
        let monitors = items.as_ref().map_or(&[][..], |m| m.0.as_slice());
        for slot in 0..monitors.len().max(1) {
            let target = Target { generation, mon: screen.mon, slot };
            let path = device_path(screen.mon, slot).unwrap_or_default();
            let id = if slot == 0 && path.is_empty() { &screen.id } else { &path };
            let info = outputs.iter().find(|o| o.path.eq_ignore_ascii_case(id));
            let (port, friendly) = info.map_or((Port::Unknown, ""), |o| (o.port, o.name.as_str()));
            found.add(target, path, port, friendly, monitors.get(slot));
        }
    }
    found
}

fn write(d: &Display) -> bool {
    if crate::display_power::off() { return false; }
    let Some(items) = physical(d.target.mon) else { return false };
    let Some(m) = items.0.get(d.target.slot) else { return false };
    if !d.path.is_empty() && device_path(d.target.mon, d.target.slot).as_deref() != Some(d.path.as_str()) { return false; }
    if name(m) != d.description || STATE.lock().unwrap().generation != d.target.generation { return false; }
    let value = match d.channel {
        Channel::Vcp => d.value(),
        Channel::Brightness => {
            if unsafe { SetMonitorBrightness(m.hPhysicalMonitor, d.value()) } != 0 { return true; }
            // 高层写入失败时也要先验证低层读数，并按 VCP 自己的量程换算。
            let Some((_, _, max, _)) = reading(None, || vcp(m).ok()) else { return false };
            if STATE.lock().unwrap().generation != d.target.generation || crate::display_power::off() { return false; }
            (max as f32 * d.level.clamp(0.0, 1.0)).round() as u32
        }
    };
    unsafe { SetVCPFeature(m.hPhysicalMonitor, LUMINANCE, value) != 0 }
}

#[derive(Default)]
struct State {
    generation: u64,
    displays: Vec<Display>,
    unavailable: Vec<String>,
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
            self.invalidate();
        }
    }
    fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.pending.clear();
        self.displays.clear();
        self.unavailable.clear();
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

/// 可调屏幕、是否正在探测、已确认外接但无法调节的显示器名称。
pub fn snapshot() -> (Vec<Display>, bool, Vec<String>) {
    let state = STATE.lock().unwrap();
    (state.displays.clone(), state.refresh, state.unavailable.clone())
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
            if target.generation != state.generation { continue; }
            state.displays.retain(|d| d.target != target);
            if d.external { state.unavailable.push(d.name); }
            state.checked = None;
        } else if state.refresh {
            let generation = state.generation;
            drop(state);
            let found = scan(generation);
            let mut state = STATE.lock().unwrap();
            if generation != state.generation { continue; }
            // 探测期间可能正在拖动旧滑块，先写入再读回，避免读数覆盖最新操作。
            if !state.pending.is_empty() { continue; }
            state.displays = found.displays;
            state.unavailable = found.unavailable;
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
        let outputs = outputs();
        let screens = crate::view::displays();
        println!("检测到 {} 块逻辑屏幕", screens.len());
        for (index, screen) in screens.iter().enumerate() {
            let r = screen.rect;
            let label = format!("屏幕 {} {}×{} {}", index + 1, r.right - r.left, r.bottom - r.top,
                if screen.primary { "主屏" } else { "副屏" });
            let output = outputs.iter().find(|o| o.path.eq_ignore_ascii_case(&screen.id));
            if let Some(o) = output { println!("{label} [{}] {:?}", o.name, o.port); }
            if output.is_some_and(|o| o.port == Port::Internal) {
                println!("{label} 内置屏使用 LCD 通道");
                continue;
            }
            let Some(items) = physical(screen.mon) else {
                println!("{label} 未获得物理显示器，DDC/CI 不可用");
                continue;
            };
            for (slot, m) in items.0.iter().enumerate() {
                let title = format!("{label} 第 {} 个物理显示器 [{}]", slot + 1, name(m));
                let (hi, low) = (high(m), vcp(m));
                let (mut flags, mut temperatures) = (0, 0);
                let capabilities = if unsafe { GetMonitorCapabilities(m.hPhysicalMonitor, &mut flags, &mut temperatures) } == 0 {
                    Err(unsafe { windows::Win32::Foundation::GetLastError() }.0)
                } else { Ok(flags) };
                println!("{title} 能力={capabilities:?} 高层亮度={hi:?} VCP 0x10={low:?}");
                match reading(hi.ok(), || low.ok()) {
                    Some((channel, min, max, level)) => println!("{title} {channel:?} 亮度范围 {min}–{max}，当前 {:.0}%", level * 100.0),
                    None => println!("{title} DDC/CI 亮度不可读或范围无效"),
                }
            }
        }
    }

    fn display(slot: usize) -> Display {
        Display {
            target: Target { generation: 0, mon: 7, slot }, name: String::new(), level: 0.5, min: 10, max: 210,
            channel: Channel::Brightness, path: String::new(), description: String::new(), external: true,
        }
    }
    #[test]
    fn high_level_brightness_precedes_validated_vcp_fallback() {
        assert_eq!(reading(Some((20, 70, 120)), || panic!("不需要 VCP")), Some((Channel::Brightness, 20, 120, 0.5)));
        for high in [None, Some((0, 0, 0)), Some((10, 3, 65))] {
            assert_eq!(reading(high, || Some((MC_SET_PARAMETER, 80, 320))), Some((Channel::Vcp, 0, 320, 0.25)));
        }
        for invalid in [None, Some((MC_MOMENTARY, 50, 100)), Some((MC_SET_PARAMETER, 0, 0)),
            Some((MC_SET_PARAMETER, 105, 100)), Some((MC_SET_PARAMETER, 10, 65536))] {
            assert_eq!(reading(None, || invalid), None);
        }
    }
    #[test]
    fn only_unavailable_external_monitors_get_a_notice() {
        let mut scan = Scan::default();
        let t = display(0).target;
        for link in [DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_OTHER, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL] {
            scan.add(t, String::new(), port(link), "不应重复", None);
        }
        assert!(scan.unavailable.is_empty());
        scan.add(t, String::new(), port(DISPLAYCONFIG_OUTPUT_TECHNOLOGY_HDMI), "Mi Monitor", None);
        scan.add(t, String::new(), port(DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EXTERNAL), "", None);
        assert_eq!(scan.unavailable, ["Mi Monitor", ""]);
        assert!(scan.displays.is_empty());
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
        s.unavailable.push("Mi Monitor".into());
        s.invalidate();
        assert!(s.unavailable.is_empty());
        let mut replacement = display(0);
        replacement.target.generation = s.generation;
        s.displays.push(replacement);
        assert!(s.pending.is_empty() && !s.queue(a, 0.0));
        assert_eq!(s.displays[0].value(), 110);
    }
}
