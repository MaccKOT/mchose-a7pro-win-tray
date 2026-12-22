#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use hidapi::{HidApi, HidDevice};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIconBuilder};

// ---------------------------------------------------------------- настройки

const LOW_BATTERY: u8 = 30;
const POLL_INTERVAL: Duration = Duration::from_secs(30);
const MIN_GAP: Duration = Duration::from_millis(25);

const VENDOR_IDS: [u16; 2] = [0x5253, 0x3837];
const USAGE_PAGES: [u16; 2] = [0xFF01, 0xFF0B];

const REPORT_SHORT: u8 = 0x11;
const REPORT_LONG: u8 = 0x12;

// ---------------------------------------------------------------- утилиты

fn hex_dump(data: &[u8]) -> String {
    data.iter()
        .map(|b| format!("{:02x}", b))
        .collect::<Vec<_>>()
        .join(" ")
}

fn u16le(d: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([d[at], d[at + 1]])
}

// ---------------------------------------------------------------- протокол

fn pace() {
    static LAST: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    let cell = LAST.get_or_init(|| Mutex::new(None));
    let mut last = cell.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(t) = *last {
        let since = t.elapsed();
        if since < MIN_GAP {
            std::thread::sleep(MIN_GAP - since);
        }
    }
    *last = Some(Instant::now());
}

const FEATURE_LEN: usize = 65; // 64 байта + report ID

fn request(dev: &HidDevice, report: u8, body: &[u8]) -> Result<Vec<u8>, String> {
    let command = body[0];

    // Буфер всегда 65 байт: Windows HidD_SetFeature требует
    // не меньше FeatureReportByteLength (65 для FF01:0001).
    let mut out = vec![0xFFu8; FEATURE_LEN];
    out[0] = report;
    for (i, b) in body.iter().enumerate() {
        if 1 + i < FEATURE_LEN {
            out[1 + i] = b ^ 0xFF;
        }
    }

    eprintln!(
        "[req] report=0x{:02x} cmd=0x{:02x} send[{}]: {}",
        report,
        command,
        out.len(),
        hex_dump(&out[..out.len().min(24)])
    );

    let mut last_err = String::from("нет ответа");
    for attempt in 0..6u64 {
        pace();
        dev.send_feature_report(&out)
            .map_err(|e| format!("send_feature_report: {e}"))?;
        std::thread::sleep(Duration::from_millis(20));

        let mut buf = vec![0u8; FEATURE_LEN];
        buf[0] = report;
        pace();
        let n = dev
            .get_feature_report(&mut buf)
            .map_err(|e| format!("get_feature_report: {e}"))?;
        buf.truncate(n.max(2));

        eprintln!(
            "[req] attempt {} got n={} bytes: {}",
            attempt + 1,
            n,
            hex_dump(&buf[..buf.len().min(24)])
        );

        if buf.len() >= 3 && (buf[1] ^ 0xFF) == command && buf[2..].iter().any(|&b| b != 0) {
            eprintln!("[req] echo match");
            return Ok(buf[2..].iter().map(|b| b ^ 0xFF).collect());
        }
        last_err = format!("попытка {}: эхо команды не совпало", attempt + 1);
        std::thread::sleep(Duration::from_millis(30 * (attempt + 1)));
    }
    Err(last_err)
}

// ---------------------------------------------------------------- состояние

#[derive(Clone, Default)]
struct MouseStatus {
    online: bool,
    battery: Option<u8>,
    charging: bool,
    dpi: Option<u16>,
    stage: Option<usize>,
    stages: Option<usize>,
}

fn read_battery(dev: &HidDevice) -> Option<(u8, bool, bool)> {
    for attempt in 1..=4 {
        match request(dev, REPORT_SHORT, &[0x06]) {
            Ok(d) => {
                eprintln!("[battery] attempt {} parsed len={}", attempt, d.len());
                if d.len() < 11 {
                    eprintln!("[battery] too short, retrying");
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
                if u16le(&d, 0) == 0 {
                    eprintln!("[battery] vid==0 (mouse asleep?), retrying");
                    std::thread::sleep(Duration::from_millis(120));
                    continue;
                }
                let online = d[8] & 0b0000_1000 != 0;
                eprintln!(
                    "[battery] OK percent={} charging={} online={}",
                    d[9],
                    d[10] != 0,
                    online
                );
                return Some((d[9], d[10] != 0, online));
            }
            Err(e) => {
                eprintln!("[battery] attempt {} error: {}", attempt, e);
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        }
    }
    eprintln!("[battery] all attempts failed");
    None
}

fn read_dpi(dev: &HidDevice) -> Option<(u16, usize, usize)> {
    match request(dev, REPORT_LONG, &[0x67]) {
        Ok(d) => {
            eprintln!("[dpi] parsed len={}", d.len());
            if d.len() < 63 || d[..63].iter().all(|&b| b == 0) {
                eprintln!("[dpi] too short or zero block");
                return None;
            }
            let stage = (d[2] & 0x0F) as usize;
            let enabled = (d[16] as usize).clamp(1, 6);
            let value = u16le(&d, 4 + stage * 2);
            eprintln!(
                "[dpi] stage={} enabled={} value={}",
                stage + 1,
                enabled,
                value
            );
            Some((value, stage + 1, enabled))
        }
        Err(e) => {
            eprintln!("[dpi] error: {}", e);
            None
        }
    }
}

const FF01_USAGE: u16 = 0x0001;

fn find_device(api: &HidApi) -> Option<HidDevice> {
    let mut fallback: Option<HidDevice> = None;

    for info in api.device_list() {
        if !VENDOR_IDS.contains(&info.vendor_id()) {
            continue;
        }

        let is_ff01 = info.usage_page() == 0xFF01 && info.usage() == FF01_USAGE;
        let is_ff0b = info.usage_page() == 0xFF0B;

        if is_ff01 {
            match api.open_path(info.path()) {
                Ok(dev) => {
                    eprintln!(
                        "[find] OPENED FF01:0001 path={}",
                        info.path().to_string_lossy()
                    );
                    return Some(dev);
                }
                Err(e) => eprintln!("[find] open FF01 failed: {}", e),
            }
        } else if is_ff0b && fallback.is_none() {
            // FF0B оставляем только как крайний fallback
            if let Ok(dev) = api.open_path(info.path()) {
                eprintln!(
                    "[find] FF0B fallback path={}",
                    info.path().to_string_lossy()
                );
                fallback = Some(dev);
            }
        }
    }

    eprintln!("[find] no FF01:0001 device");
    fallback
}

fn poll_once(api: &HidApi) -> MouseStatus {
    let mut st = MouseStatus::default();
    let Some(dev) = find_device(api) else {
        return st;
    };
    if let Some((percent, charging, online)) = read_battery(&dev) {
        st.battery = Some(percent);
        st.charging = charging;
        st.online = online;
    }
    if let Some((dpi, stage, stages)) = read_dpi(&dev) {
        st.dpi = Some(dpi);
        st.stage = Some(stage);
        st.stages = Some(stages);
    }
    st
}

// ---------------------------------------------------------------- диагностика

fn try_read_push(dev: &HidDevice, duration_ms: u64) {
    eprintln!("[push] reading input reports for {}ms...", duration_ms);
    if let Err(e) = dev.set_blocking_mode(false) {
        eprintln!("[push] set_blocking_mode(false) error: {}", e);
    }
    let start = Instant::now();
    let mut buf = [0u8; 65];
    while start.elapsed() < Duration::from_millis(duration_ms) {
        match dev.read(&mut buf) {
            Ok(0) => std::thread::sleep(Duration::from_millis(10)),
            Ok(n) => eprintln!("[push] got {} bytes: {}", n, hex_dump(&buf[..n])),
            Err(e) => {
                eprintln!("[push] read error: {}", e);
                break;
            }
        }
    }
    let _ = dev.set_blocking_mode(true);
    eprintln!("[push] done");
}

fn run_diagnostics() {
    eprintln!("=== MCHOSE A7 Pro Diagnostic ===");
    let Ok(api) = HidApi::new() else {
        eprintln!("HidApi::new() failed");
        return;
    };

    eprintln!("--- HID device list ---");
    for info in api.device_list() {
        let mark =
            if VENDOR_IDS.contains(&info.vendor_id()) || USAGE_PAGES.contains(&info.usage_page()) {
                "***"
            } else {
                "   "
            };
        eprintln!(
            "{} VID={:04x} PID={:04x} UP={:04x} Usage={:04x} path={}",
            mark,
            info.vendor_id(),
            info.product_id(),
            info.usage_page(),
            info.usage(),
            info.path().to_string_lossy()
        );
    }

    eprintln!("--- Finding device ---");
    let Some(dev) = find_device(&api) else {
        eprintln!("no matching device found; stopping");
        return;
    };

    eprintln!("--- Battery request (0x11 0x06) ---");
    match request(&dev, REPORT_SHORT, &[0x06]) {
        Ok(d) => {
            eprintln!("battery response {} bytes: {}", d.len(), hex_dump(&d));
            if d.len() >= 11 {
                eprintln!("  vid/pid: 0x{:04x}", u16le(&d, 0));
                eprintln!("  online:  {}", d[8] & 0b1000 != 0);
                eprintln!("  battery: {}%", d[9]);
                eprintln!("  charging: {}", d[10] != 0);
            }
        }
        Err(e) => eprintln!("battery error: {}", e),
    }

    eprintln!("--- DPI request (0x12 0x67) ---");
    match request(&dev, REPORT_LONG, &[0x67]) {
        Ok(d) => {
            eprintln!("dpi response {} bytes: {}", d.len(), hex_dump(&d));
            if d.len() >= 63 {
                let stage = (d[2] & 0x0F) as usize;
                let enabled = (d[16] as usize).clamp(1, 6);
                let value = u16le(&d, 4 + stage * 2);
                eprintln!("  stage: {} / {}", stage + 1, enabled);
                eprintln!("  DPI: {}", value);
            }
        }
        Err(e) => eprintln!("dpi error: {}", e),
    }

    eprintln!("--- Push notification test (2s) ---");
    try_read_push(&dev, 2000);

    eprintln!("=== Diagnostic complete ===");
}

// ---------------------------------------------------------------- оповещение

fn notify_low_battery(percent: u8) {
    let body = format!("Заряд {}% — поставьте мышь на зарядку.", percent);
    let _ = tauri_winrt_notification::Toast::new("MCHOSE A7 Pro")
        .title("Низкий заряд мыши")
        .text1(body.as_str())
        .show();
}

// ---------------------------------------------------------------- иконки

fn circle_icon(color: [u8; 3]) -> Icon {
    const S: u32 = 32;
    let mut rgba = vec![0u8; (S * S * 4) as usize];
    let c = (S as f32 - 1.0) / 2.0;
    let r = 13.0;
    for y in 0..S {
        for x in 0..S {
            let dx = x as f32 - c;
            let dy = y as f32 - c;
            if dx * dx + dy * dy <= r * r {
                let i = ((y * S + x) * 4) as usize;
                rgba[i] = color[0];
                rgba[i + 1] = color[1];
                rgba[i + 2] = color[2];
                rgba[i + 3] = 255;
            }
        }
    }
    Icon::from_rgba(rgba, S, S).unwrap()
}

const GRAY: [u8; 3] = [140, 140, 140];
const GREEN: [u8; 3] = [46, 160, 67];
const YELLOW: [u8; 3] = [230, 160, 0];
const RED: [u8; 3] = [220, 50, 50];
const BLUE: [u8; 3] = [64, 132, 255];

fn pick_color(st: &MouseStatus) -> [u8; 3] {
    match st.battery {
        None => GRAY,
        Some(_) if st.charging => BLUE,
        Some(p) if p < 10 => RED,
        Some(p) if p < LOW_BATTERY => YELLOW,
        _ => GREEN,
    }
}

// ---------------------------------------------------------------- фон

fn poll_thread(status: Arc<Mutex<MouseStatus>>, dirty: Arc<AtomicBool>, force: Arc<AtomicBool>) {
    let mut low_alerted = false;
    let mut deadline = Instant::now();
    let mut api: Option<HidApi> = HidApi::new().ok();

    loop {
        let due = Instant::now() >= deadline;
        if due || force.swap(false, Ordering::Relaxed) {
            eprintln!("[poll] due, polling...");
            deadline = Instant::now() + POLL_INTERVAL;

            if api.is_none() {
                api = HidApi::new().ok();
            }
            let st = match api {
                Some(ref api) => poll_once(api),
                None => MouseStatus::default(),
            };

            if let Some(p) = st.battery {
                if st.charging || p >= LOW_BATTERY {
                    low_alerted = false;
                } else if !low_alerted {
                    low_alerted = true;
                    notify_low_battery(p);
                }
            }

            if let Ok(mut s) = status.lock() {
                *s = st;
            }
            dirty.store(true, Ordering::Relaxed);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

// ---------------------------------------------------------------- трей

fn main() {
    if std::env::args().any(|a| a == "--diag") {
        run_diagnostics();
        return;
    }

    let status = Arc::new(Mutex::new(MouseStatus::default()));
    let dirty = Arc::new(AtomicBool::new(false));
    let force = Arc::new(AtomicBool::new(false));

    {
        let status = Arc::clone(&status);
        let dirty = Arc::clone(&dirty);
        let force = Arc::clone(&force);
        std::thread::spawn(move || poll_thread(status, dirty, force));
    }

    let mi_battery = MenuItem::new("Заряд: …", false, None);
    let mi_dpi = MenuItem::new("DPI: …", false, None);
    let mi_state = MenuItem::new("Состояние: …", false, None);
    let mi_check = MenuItem::new("Проверить сейчас", true, None);
    let mi_quit = MenuItem::new("Выход", true, None);

    let menu = Menu::new();
    let _ = menu.append_items(&[
        &mi_battery,
        &mi_dpi,
        &mi_state,
        &PredefinedMenuItem::separator(),
        &mi_check,
        &mi_quit,
    ]);

    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("MCHOSE A7 Pro")
        .with_icon(circle_icon(GRAY))
        .with_menu_on_left_click(true)
        .build()
        .expect("не удалось создать иконку в трее");

    let event_loop = EventLoopBuilder::<()>::with_user_event().build();

    event_loop.run(move |_event, _target, control_flow| {
        *control_flow = ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(50));

        while let Ok(ev) = MenuEvent::receiver().try_recv() {
            if ev.id == *mi_check.id() {
                force.store(true, Ordering::Relaxed);
            } else if ev.id == *mi_quit.id() {
                std::process::exit(0);
            }
        }

        if dirty.swap(false, Ordering::Relaxed) {
            let st = status.lock().map(|s| s.clone()).unwrap_or_default();
            let color = pick_color(&st);
            let _ = tray.set_icon(Some(circle_icon(color)));

            let battery_text = match (st.battery, st.charging) {
                (Some(p), true) => format!("Заряд: {}% (заряжается)", p),
                (Some(p), false) => format!("Заряд: {}%", p),
                (None, _) => "Заряд: нет данных".to_string(),
            };
            let dpi_text = match (st.dpi, st.stage, st.stages) {
                (Some(dpi), Some(stage), Some(total)) => {
                    format!("DPI: {} · ступень {} из {}", dpi, stage, total)
                }
                _ => "DPI: нет данных".to_string(),
            };
            let state_text = if st.battery.is_some() && st.online {
                "Мышь на связи".to_string()
            } else if st.charging {
                "Мышь на зарядке".to_string()
            } else {
                "Нет связи с мышью".to_string()
            };

            let _ = mi_battery.set_text(battery_text);
            let _ = mi_dpi.set_text(dpi_text);
            let _ = mi_state.set_text(state_text);

            let tip = match (st.battery, st.dpi) {
                (Some(p), Some(dpi)) => format!("A7 Pro: {}% · {} DPI", p, dpi),
                (Some(p), None) => format!("A7 Pro: {}%", p),
                _ => "MCHOSE A7 Pro: нет связи".to_string(),
            };
            let _ = tray.set_tooltip(Some(&tip));
        }
    });
}
