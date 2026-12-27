#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use hidapi::{HidApi, HidDevice};
use tao::event::Event;
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder, TrayIconEvent};

// ---------------------------------------------------------------- settings

const LOW_BATTERY_PERCENT: u8 = 30;
const CRITICAL_BATTERY_PERCENT: u8 = 10;

// No background polling: measurements are demand-driven only.
const HOVER_COOLDOWN: Duration = Duration::from_secs(60);
const MANUAL_MIN_GAP: Duration = Duration::from_secs(2);
const UI_FALLBACK_TICK: Duration = Duration::from_millis(500);

const HID_MIN_GAP: Duration = Duration::from_millis(25);
const REQUEST_ATTEMPTS: u32 = 3;
const BATTERY_ATTEMPTS: u32 = 2;

const FEATURE_REPORT_LEN: usize = 65; // 64 payload bytes + report id
const REPORT_SHORT: u8 = 0x11;
const REPORT_LONG: u8 = 0x12;
const CMD_BATTERY: u8 = 0x06;
const CMD_DPI: u8 = 0x67;

const BATTERY_PAYLOAD_MIN: usize = 11;
const DPI_PAYLOAD_LEN: usize = 63;
const MAX_DPI_STAGES: usize = 6;
const ONLINE_FLAG: u8 = 0b0000_1000;

const VENDOR_IDS: [u16; 2] = [0x5253, 0x3837];
// Fill this from `--diag` output. Empty slice means "match by vendor id only".
const PRODUCT_IDS: &[u16] = &[];

const FF01_USAGE_PAGE: u16 = 0xFF01;
const FF01_USAGE: u16 = 0x0001;
const FF0B_USAGE_PAGE: u16 = 0xFF0B;

// ---------------------------------------------------------------- helpers

fn hex_dump(data: &[u8]) -> String {
    data.iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn read_u16_le(data: &[u8], offset: usize) -> Option<u16> {
    let bytes = data.get(offset..offset + 2)?;
    Some(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn shorten(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let head: String = text.chars().take(max_chars).collect();
    format!("{head}…")
}

fn format_age(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    if seconds < 60 {
        return "только что".to_string();
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        return format!("{minutes} мин назад");
    }
    let hours = minutes / 60;
    if hours < 24 {
        return format!("{hours} ч назад");
    }
    format!("{} дн назад", hours / 24)
}

// ---------------------------------------------------------------- protocol

/// Global rate limiter for HID calls, shared by every request in this process.
fn hid_pace() {
    static LAST_CALL: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();

    let cell = LAST_CALL.get_or_init(|| Mutex::new(None));
    let mut last_call = cell.lock().unwrap_or_else(|poisoned| poisoned.into_inner());

    if let Some(previous) = *last_call {
        let since = previous.elapsed();
        if since < HID_MIN_GAP {
            std::thread::sleep(HID_MIN_GAP - since);
        }
    }
    *last_call = Some(Instant::now());
}

fn request(dev: &HidDevice, report_id: u8, body: &[u8]) -> Result<Vec<u8>, String> {
    let Some(&command) = body.first() else {
        return Err("empty request body".to_string());
    };
    if body.len() > FEATURE_REPORT_LEN - 1 {
        return Err(format!("request body too long: {} bytes", body.len()));
    }

    // Windows HidD_SetFeature requires the full FeatureReportByteLength (65).
    let mut outgoing = vec![0xFFu8; FEATURE_REPORT_LEN];
    outgoing[0] = report_id;
    for (index, byte) in body.iter().enumerate() {
        outgoing[1 + index] = byte ^ 0xFF;
    }

    let mut last_error = String::from("no response");

    for attempt in 1..=REQUEST_ATTEMPTS {
        hid_pace();
        dev.send_feature_report(&outgoing)
            .map_err(|error| format!("send_feature_report: {error}"))?;

        std::thread::sleep(Duration::from_millis(20));

        let mut incoming = vec![0u8; FEATURE_REPORT_LEN];
        incoming[0] = report_id;
        hid_pace();
        let received = dev
            .get_feature_report(&mut incoming)
            .map_err(|error| format!("get_feature_report: {error}"))?;
        incoming.truncate(received);

        let echo_matches = incoming.len() >= 3 && (incoming[1] ^ 0xFF) == command;
        let has_payload = incoming.len() >= 3 && incoming[2..].iter().any(|&byte| byte != 0);
        if echo_matches && has_payload {
            return Ok(incoming[2..].iter().map(|byte| byte ^ 0xFF).collect());
        }

        last_error = format!("attempt {attempt}: echo mismatch (n={received})");
        if attempt < REQUEST_ATTEMPTS {
            std::thread::sleep(Duration::from_millis(40 * u64::from(attempt)));
        }
    }

    Err(last_error)
}

// ---------------------------------------------------------------- readings

#[derive(Debug, Clone, Copy)]
struct BatteryReading {
    percent: u8,
    is_charging: bool,
    is_online: bool,
}

#[derive(Debug, Clone, Copy)]
struct DpiReading {
    value: u16,
    stage_number: usize,
    stages_total: usize,
}

fn read_battery(dev: &HidDevice) -> Result<BatteryReading, String> {
    let mut last_error = String::from("no response");

    for attempt in 1..=BATTERY_ATTEMPTS {
        match request(dev, REPORT_SHORT, &[CMD_BATTERY]) {
            Ok(payload) => {
                if payload.len() < BATTERY_PAYLOAD_MIN {
                    last_error = format!("battery payload too short: {} bytes", payload.len());
                } else if read_u16_le(&payload, 0) == Some(0) {
                    // Dongle answers with an empty frame while the mouse is asleep or off.
                    last_error = "mouse asleep or offline (vid=0)".to_string();
                } else if payload[9] > 100 {
                    last_error = format!("implausible battery value: {}", payload[9]);
                } else {
                    return Ok(BatteryReading {
                        percent: payload[9],
                        is_charging: payload[10] != 0,
                        is_online: payload[8] & ONLINE_FLAG != 0,
                    });
                }
            }
            Err(error) => last_error = error,
        }

        if attempt < BATTERY_ATTEMPTS {
            std::thread::sleep(Duration::from_millis(120));
        }
    }

    Err(last_error)
}

fn read_dpi(dev: &HidDevice) -> Result<DpiReading, String> {
    let payload = request(dev, REPORT_LONG, &[CMD_DPI])?;

    if payload.len() < DPI_PAYLOAD_LEN {
        return Err(format!("dpi payload too short: {} bytes", payload.len()));
    }
    if payload[..DPI_PAYLOAD_LEN].iter().all(|&byte| byte == 0) {
        return Err("dpi block is empty".to_string());
    }

    // Device may report 0 stages; clamp keeps the UI sane, stage index is validated below.
    let stages_total = (payload[16] as usize).clamp(1, MAX_DPI_STAGES);
    let stage_index = (payload[2] & 0x0F) as usize;
    if stage_index >= stages_total {
        return Err(format!(
            "dpi stage index {stage_index} out of range ({stages_total} stages)"
        ));
    }

    let value = read_u16_le(&payload, 4 + stage_index * 2).ok_or("dpi value out of bounds")?;
    if value == 0 {
        return Err("dpi value is zero".to_string());
    }

    Ok(DpiReading {
        value,
        stage_number: stage_index + 1,
        stages_total,
    })
}

fn open_vendor_device(api: &HidApi) -> Result<HidDevice, String> {
    // Caller creates a fresh HidApi per measurement, so the device list is already current.
    let mut fallback: Option<HidDevice> = None;

    for info in api.device_list() {
        if !VENDOR_IDS.contains(&info.vendor_id()) {
            continue;
        }
        if !PRODUCT_IDS.is_empty() && !PRODUCT_IDS.contains(&info.product_id()) {
            continue;
        }

        let is_ff01 = info.usage_page() == FF01_USAGE_PAGE && info.usage() == FF01_USAGE;
        let is_ff0b = info.usage_page() == FF0B_USAGE_PAGE;

        if is_ff01 {
            match api.open_path(info.path()) {
                Ok(device) => return Ok(device),
                Err(error) => eprintln!("[hid] open FF01 failed: {error}"),
            }
        } else if is_ff0b && fallback.is_none() {
            // FF0B is a last-resort collection, FF01:0001 is the protocol one.
            if let Ok(device) = api.open_path(info.path()) {
                fallback = Some(device);
            }
        }
    }

    fallback.ok_or_else(|| "no vendor HID collection found".to_string())
}

// ---------------------------------------------------------------- status

#[derive(Clone, Default)]
struct MouseStatus {
    battery_percent: Option<u8>,
    is_charging: bool,
    is_online: bool,
    dpi: Option<u16>,
    dpi_stage: Option<usize>,
    dpi_stages_total: Option<usize>,
    last_success_at: Option<Instant>,
    last_error: Option<String>,
}

fn measure_mouse() -> MouseStatus {
    let mut status = MouseStatus::default();

    // A fresh HidApi is a fresh device snapshot: a hot-plugged dongle is visible
    // without carrying mutable enumeration state between measurements.
    let api = match HidApi::new() {
        Ok(api) => api,
        Err(error) => {
            status.last_error = Some(format!("HidApi::new(): {error}"));
            return status;
        }
    };

    let device = match open_vendor_device(&api) {
        Ok(device) => device,
        Err(error) => {
            status.last_error = Some(error);
            return status;
        }
    };

    let battery = match read_battery(&device) {
        Ok(reading) => reading,
        Err(error) => {
            // Skip the DPI query: the mouse is likely asleep and a second
            // radio round trip would only keep it awake.
            status.last_error = Some(error);
            return status;
        }
    };

    status.battery_percent = Some(battery.percent);
    status.is_charging = battery.is_charging;
    status.is_online = battery.is_online;
    status.last_success_at = Some(Instant::now());

    match read_dpi(&device) {
        Ok(reading) => {
            status.dpi = Some(reading.value);
            status.dpi_stage = Some(reading.stage_number);
            status.dpi_stages_total = Some(reading.stages_total);
        }
        Err(error) => status.last_error = Some(error),
    }

    status
}

// ---------------------------------------------------------------- worker

#[derive(Clone, Copy, PartialEq, Eq)]
enum RefreshTrigger {
    Startup,
    Hover,
    Manual,
}

impl RefreshTrigger {
    fn min_gap(self) -> Duration {
        match self {
            RefreshTrigger::Startup => Duration::ZERO,
            RefreshTrigger::Hover => HOVER_COOLDOWN,
            RefreshTrigger::Manual => MANUAL_MIN_GAP,
        }
    }
}

fn refresh_worker(
    requests: Receiver<RefreshTrigger>,
    status: Arc<Mutex<MouseStatus>>,
    is_refreshing: Arc<AtomicBool>,
    ui_wake: EventLoopProxy<()>,
) {
    let mut last_refresh_at: Option<Instant> = None;
    let mut low_battery_notified = false;

    // Blocking recv: the thread sleeps in the kernel, no polling loop at all.
    while let Ok(trigger) = requests.recv() {
        // Collapse a burst of hover events into a single measurement.
        while requests.try_recv().is_ok() {}

        if let Some(previous) = last_refresh_at {
            if previous.elapsed() < trigger.min_gap() {
                continue;
            }
        }

        is_refreshing.store(true, Ordering::Relaxed);
        let _ = ui_wake.send_event(());

        let measured = measure_mouse();

        last_refresh_at = Some(Instant::now());
        maybe_notify_low_battery(&measured, &mut low_battery_notified);

        // Recover from a poisoned lock: a stale UI is worse than a partial update.
        *status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = measured;
        is_refreshing.store(false, Ordering::Relaxed);
        let _ = ui_wake.send_event(());
    }
}

fn maybe_notify_low_battery(status: &MouseStatus, already_notified: &mut bool) {
    let Some(percent) = status.battery_percent else {
        return;
    };
    // Do not nag when the mouse is simply switched off.
    if !status.is_online {
        return;
    }
    if status.is_charging || percent >= LOW_BATTERY_PERCENT {
        *already_notified = false;
        return;
    }
    if *already_notified {
        return;
    }

    *already_notified = true;
    notify_low_battery(percent);
}

fn notify_low_battery(percent: u8) {
    let body = format!("Заряд {percent}% — поставьте мышь на зарядку.");
    let result = tauri_winrt_notification::Toast::new("MCHOSE A7 Pro")
        .title("Низкий заряд мыши")
        .text1(body.as_str())
        .show();

    if let Err(error) = result {
        eprintln!("[toast] failed to show notification: {error}");
    }
}

// ---------------------------------------------------------------- icons

const GRAY: [u8; 3] = [140, 140, 140];
const GREEN: [u8; 3] = [46, 160, 67];
const YELLOW: [u8; 3] = [230, 160, 0];
const RED: [u8; 3] = [220, 50, 50];
const BLUE: [u8; 3] = [64, 132, 255];

fn pick_color(status: &MouseStatus) -> [u8; 3] {
    match status.battery_percent {
        None => GRAY,
        Some(_) if status.is_charging => BLUE,
        Some(percent) if percent < CRITICAL_BATTERY_PERCENT => RED,
        Some(percent) if percent < LOW_BATTERY_PERCENT => YELLOW,
        Some(_) => GREEN,
    }
}

fn circle_icon(color: [u8; 3]) -> Icon {
    const SIZE: u32 = 32;
    const RADIUS: f32 = 13.0;

    let mut rgba = vec![0u8; (SIZE * SIZE * 4) as usize];
    let center = (SIZE as f32 - 1.0) / 2.0;

    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            if dx * dx + dy * dy > RADIUS * RADIUS {
                continue;
            }
            let index = ((y * SIZE + x) * 4) as usize;
            rgba[index] = color[0];
            rgba[index + 1] = color[1];
            rgba[index + 2] = color[2];
            rgba[index + 3] = 255;
        }
    }

    Icon::from_rgba(rgba, SIZE, SIZE).expect("32x32 RGBA buffer is always valid")
}

// ---------------------------------------------------------------- tray UI

struct MenuTexts {
    battery: String,
    dpi: String,
    state: String,
    updated: String,
    tooltip: String,
}

fn format_menu_texts(status: &MouseStatus, is_refreshing: bool) -> MenuTexts {
    let battery = match (status.battery_percent, status.is_charging) {
        (Some(percent), true) => format!("Заряд: {percent}% (заряжается)"),
        (Some(percent), false) => format!("Заряд: {percent}%"),
        (None, _) => "Заряд: нет данных".to_string(),
    };

    let dpi = match (status.dpi, status.dpi_stage, status.dpi_stages_total) {
        (Some(value), Some(stage), Some(total)) => {
            format!("DPI: {value} · ступень {stage} из {total}")
        }
        _ => "DPI: нет данных".to_string(),
    };

    let state = format_state(status, is_refreshing);

    let updated = match status.last_success_at {
        Some(moment) => format!("Обновлено: {}", format_age(moment.elapsed())),
        None => "Обновлено: ещё не измерялось".to_string(),
    };

    let tooltip = match (status.battery_percent, status.dpi) {
        (Some(percent), Some(dpi)) => format!("A7 Pro: {percent}% · {dpi} DPI"),
        (Some(percent), None) => format!("A7 Pro: {percent}%"),
        (None, _) => "MCHOSE A7 Pro: нет данных".to_string(),
    };

    MenuTexts {
        battery,
        dpi,
        state,
        updated,
        tooltip,
    }
}

fn format_state(status: &MouseStatus, is_refreshing: bool) -> String {
    if is_refreshing {
        return "Состояние: обновление…".to_string();
    }
    if status.battery_percent.is_some() && status.is_online {
        return "Состояние: мышь на связи".to_string();
    }
    if status.is_charging {
        return "Состояние: мышь на зарядке".to_string();
    }
    if let Some(error) = &status.last_error {
        return format!("Состояние: {}", shorten(error, 70));
    }
    "Состояние: нет связи с мышью".to_string()
}

struct TrayUi {
    tray: TrayIcon,
    battery_item: MenuItem,
    dpi_item: MenuItem,
    state_item: MenuItem,
    updated_item: MenuItem,
    refresh_item: MenuItem,
    quit_item: MenuItem,
    applied_color: Option<[u8; 3]>,
}

fn build_tray() -> Result<TrayUi, String> {
    let battery_item = MenuItem::new("Заряд: …", false, None);
    let dpi_item = MenuItem::new("DPI: …", false, None);
    let state_item = MenuItem::new("Состояние: …", false, None);
    let updated_item = MenuItem::new("Обновлено: …", false, None);
    let refresh_item = MenuItem::new("Обновить", true, None);
    let quit_item = MenuItem::new("Выход", true, None);

    let menu = Menu::new();
    menu.append_items(&[
        &battery_item,
        &dpi_item,
        &state_item,
        &updated_item,
        &PredefinedMenuItem::separator(),
        &refresh_item,
        &quit_item,
    ])
    .map_err(|error| format!("menu append failed: {error}"))?;

    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("MCHOSE A7 Pro")
        .with_icon(circle_icon(GRAY))
        .with_menu_on_left_click(true)
        .build()
        .map_err(|error| format!("tray build failed: {error}"))?;

    Ok(TrayUi {
        tray,
        battery_item,
        dpi_item,
        state_item,
        updated_item,
        refresh_item,
        quit_item,
        applied_color: Some(GRAY),
    })
}

impl TrayUi {
    fn apply(&mut self, status: &MouseStatus, is_refreshing: bool) {
        let texts = format_menu_texts(status, is_refreshing);
        let _ = self.battery_item.set_text(texts.battery);
        let _ = self.dpi_item.set_text(texts.dpi);
        let _ = self.state_item.set_text(texts.state);
        let _ = self.updated_item.set_text(texts.updated);
        let _ = self.tray.set_tooltip(Some(texts.tooltip.as_str()));

        // Touch the shell icon only when the color actually changed.
        let color = pick_color(status);
        if self.applied_color == Some(color) {
            return;
        }
        if self.tray.set_icon(Some(circle_icon(color))).is_ok() {
            self.applied_color = Some(color);
        }
    }
}

// ---------------------------------------------------------------- windows glue

#[cfg(windows)]
fn attach_parent_console() {
    use windows_sys::Win32::System::Console::{AllocConsole, AttachConsole, ATTACH_PARENT_PROCESS};

    // SAFETY: constant parent id, no pointers involved.
    unsafe {
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            AllocConsole();
        }
    }
}

#[cfg(windows)]
fn ensure_single_instance() -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    let name: Vec<u16> = "Local\\a7pro-tray-single-instance"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    // SAFETY: name is a NUL-terminated wide string owned by this frame.
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    if handle.is_null() {
        // Fail open: a missing guard is better than a dead utility.
        eprintln!("[guard] CreateMutexW failed, continuing without single-instance guard");
        return true;
    }

    // SAFETY: handle comes from the call above; GetLastError is read before any other API call.
    let already_running = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    if already_running {
        unsafe { CloseHandle(handle) };
        return false;
    }

    // Handle is intentionally leaked: the mutex must stay owned until process exit.
    true
}

// ---------------------------------------------------------------- diagnostics

fn try_read_push(dev: &HidDevice, duration_ms: u64) {
    eprintln!("[push] reading input reports for {duration_ms}ms");
    if let Err(error) = dev.set_blocking_mode(false) {
        eprintln!("[push] set_blocking_mode(false) failed: {error}");
        return;
    }

    let started = Instant::now();
    let mut buffer = [0u8; FEATURE_REPORT_LEN];
    while started.elapsed() < Duration::from_millis(duration_ms) {
        match dev.read(&mut buffer) {
            Ok(0) => std::thread::sleep(Duration::from_millis(10)),
            Ok(count) => eprintln!("[push] {count} bytes: {}", hex_dump(&buffer[..count])),
            Err(error) => {
                eprintln!("[push] read error: {error}");
                break;
            }
        }
    }

    let _ = dev.set_blocking_mode(true);
    eprintln!("[push] done");
}

fn run_diagnostics() {
    eprintln!("=== MCHOSE A7 Pro diagnostic ===");

    let api = match HidApi::new() {
        Ok(api) => api,
        Err(error) => {
            eprintln!("HidApi::new() failed: {error}");
            return;
        }
    };

    eprintln!("--- HID device list (*** = vendor match) ---");
    for info in api.device_list() {
        let mark = if VENDOR_IDS.contains(&info.vendor_id()) {
            "***"
        } else {
            "   "
        };
        eprintln!(
            "{mark} VID={:04x} PID={:04x} UP={:04x} usage={:04x} path={}",
            info.vendor_id(),
            info.product_id(),
            info.usage_page(),
            info.usage(),
            info.path().to_string_lossy()
        );
    }
    eprintln!("hint: put the PID of the FF01:0001 entry into PRODUCT_IDS");

    let device = match open_vendor_device(&api) {
        Ok(device) => device,
        Err(error) => {
            eprintln!("open failed: {error}");
            return;
        }
    };

    eprintln!("--- battery 0x{REPORT_SHORT:02x} 0x{CMD_BATTERY:02x} ---");
    match request(&device, REPORT_SHORT, &[CMD_BATTERY]) {
        Ok(payload) => eprintln!("payload: {}", hex_dump(&payload)),
        Err(error) => eprintln!("error: {error}"),
    }
    match read_battery(&device) {
        Ok(reading) => eprintln!("parsed: {reading:?}"),
        Err(error) => eprintln!("parsed error: {error}"),
    }

    eprintln!("--- dpi 0x{REPORT_LONG:02x} 0x{CMD_DPI:02x} ---");
    match read_dpi(&device) {
        Ok(reading) => eprintln!("parsed: {reading:?}"),
        Err(error) => eprintln!("parsed error: {error}"),
    }

    eprintln!("--- push test (move the mouse now) ---");
    try_read_push(&device, 3000);

    eprintln!("=== diagnostic complete ===");
}

// ---------------------------------------------------------------- main

fn main() {
    if std::env::args().any(|arg| arg == "--diag") {
        #[cfg(windows)]
        attach_parent_console();
        run_diagnostics();
        return;
    }

    #[cfg(windows)]
    if !ensure_single_instance() {
        eprintln!("another instance is already running");
        return;
    }

    let status = Arc::new(Mutex::new(MouseStatus::default()));
    let is_refreshing = Arc::new(AtomicBool::new(false));
    let (request_tx, request_rx) = mpsc::channel::<RefreshTrigger>();

    let event_loop = EventLoopBuilder::<()>::with_user_event().build();
    let ui_wake = event_loop.create_proxy();

    {
        let status = Arc::clone(&status);
        let is_refreshing = Arc::clone(&is_refreshing);
        std::thread::spawn(move || refresh_worker(request_rx, status, is_refreshing, ui_wake));
    }

    let mut ui = match build_tray() {
        Ok(ui) => ui,
        Err(error) => {
            eprintln!("{error}");
            return;
        }
    };

    // One measurement at startup: the mouse is awake because the user just launched us.
    let _ = request_tx.send(RefreshTrigger::Startup);

    event_loop.run(move |event, _target, control_flow| {
        // Fallback tick: tray channels are not guaranteed to wake a waiting loop.
        *control_flow = ControlFlow::WaitUntil(Instant::now() + UI_FALLBACK_TICK);

        let redraw = matches!(event, Event::UserEvent(()));

        while let Ok(menu_event) = MenuEvent::receiver().try_recv() {
            if menu_event.id == *ui.quit_item.id() {
                // Remove the shell icon before exit so Windows keeps no ghost entry.
                let _ = ui.tray.set_visible(false);
                std::process::exit(0);
            }
            if menu_event.id == *ui.refresh_item.id() {
                let _ = request_tx.send(RefreshTrigger::Manual);
            }
        }

        // Drain every tray event: the channel is unbounded and Move events pile up.
        while let Ok(tray_event) = TrayIconEvent::receiver().try_recv() {
            if matches!(tray_event, TrayIconEvent::Enter { .. }) {
                let _ = request_tx.send(RefreshTrigger::Hover);
            }
        }

        if redraw {
            let snapshot = status
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            ui.apply(&snapshot, is_refreshing.load(Ordering::Relaxed));
        }
    });
}
