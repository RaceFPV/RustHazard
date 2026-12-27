//! LED event manager + strip effects — port of led_event_manager.py, the
//! rh_led_handler_strip bundled plugin (the classic color effects) and the
//! rh_led_handler_character bundled plugin (text / scroll / 4-seat grid
//! rendered on the LED matrix panel).
//!
//! The strip backends: ANSI terminal emulation is always available; the
//! ws281x GPIO backend is not yet wired (needs the rpi-ws281x crate on
//! the Pi) and falls back to the ANSI/no-op backend with a warning.

use crate::state::SharedState;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tracing::debug;

// -- colors (led_event_manager.py) --

pub const fn color(red: u32, green: u32, blue: u32) -> u32 {
    (red << 16) | (green << 8) | blue
}

pub struct ColorVal;
#[allow(dead_code)]
impl ColorVal {
    pub const NONE: u32 = color(0, 0, 0);
    pub const BLUE: u32 = color(0, 31, 255);
    pub const CYAN: u32 = color(0, 255, 255);
    pub const DARK_ORANGE: u32 = color(255, 63, 0);
    pub const DARK_YELLOW: u32 = color(250, 210, 0);
    pub const GREEN: u32 = color(0, 255, 0);
    pub const LIGHT_GREEN: u32 = color(127, 255, 0);
    pub const ORANGE: u32 = color(255, 128, 0);
    pub const MINT: u32 = color(63, 255, 63);
    pub const PINK: u32 = color(255, 0, 127);
    pub const PURPLE: u32 = color(127, 0, 255);
    pub const RED: u32 = color(255, 0, 0);
    pub const SKY: u32 = color(0, 191, 255);
    pub const WHITE: u32 = color(255, 255, 255);
    pub const YELLOW: u32 = color(255, 255, 0);
}

/// Color patterns are [on, off] arrays; SOLID is null.
pub fn pattern(v: &[i64]) -> Value {
    Value::Array(v.iter().map(|&x| Value::from(x)).collect())
}
#[allow(dead_code)]
pub const PATTERN_SOLID: Value = Value::Null;

// -- strip --

/// LED strip output backends.
pub enum StripBackend {
    /// Terminal emulation (ANSI_leds.py)
    Ansi {
        pixels: Vec<u32>,
        width: usize,
        height: usize,
    },
    /// LedCtrlr over a serial port (ledctrlr_leds.py)
    LedCtrlr {
        pixels: Vec<u32>,
        changed_count: usize,
        last_changed_idx: usize,
        same_run_end: isize, // -1 when not a solid run
    },
    /// WS2812 via SPI (/dev/spidev*, as rpi5-ws2812 does)
    Spi {
        pixels: Vec<u32>,
        #[allow(dead_code)] // kept for diagnostics
        device: String,
    },
    /// No strip attached; effects run silently
    #[allow(dead_code)]
    None,
}

/// WS281x color-order remap (led_strip codes in ws281x_leds.py).
fn reorder(color: u32, order: &str) -> [u8; 3] {
    let r = ((color >> 16) & 0xFF) as u8;
    let g = ((color >> 8) & 0xFF) as u8;
    let b = (color & 0xFF) as u8;
    match order {
        "RGB" | "RGBW" => [r, g, b],
        "RBG" | "RBGW" => [r, b, g],
        "GRB" | "GRBW" => [g, r, b],
        "GBR" | "GBRW" => [g, b, r],
        "BRG" | "BRGW" => [b, r, g],
        "BGR" | "BGRW" => [b, g, r],
        _ => [r, g, b],
    }
}

/// Encodes RGB pixels as WS2812 SPI bytes (3 SPI bits per bit at 2.4MHz:
/// '1' -> 0b110, '0' -> 0b100) plus a reset-latch tail.
fn ws2812_spi_bytes(pixels: &[u32], brightness: u8, order: &str) -> Vec<u8> {
    let mut bits: Vec<bool> = Vec::with_capacity(pixels.len() * 24);
    let scale = |v: u8| (v as u16 * brightness as u16 / 255) as u8;
    for &px in pixels {
        // reorder() returns channels already in WS2812 wire order
        let wire = reorder(px, order);
        for channel in wire {
            for bit in (0..8).rev() {
                let on = scale(channel) >> bit & 1 == 1;
                bits.push(on); // 1
                bits.push(on); // 2
                bits.push(!on); // 3
            }
        }
    }
    let mut out = Vec::with_capacity(bits.len() / 8 + 32);
    for chunk in bits.chunks(8) {
        let mut byte = 0u8;
        for (i, &b) in chunk.iter().enumerate() {
            if b {
                byte |= 0x80 >> i;
            }
        }
        out.push(byte);
    }
    out.extend(std::iter::repeat(0u8).take(32)); // reset latch
    out
}

/// The serial LED controller (LedCtrlr) command/response protocol.
mod ledctrlr {
    use std::io::{Read, Write};
    use std::sync::Mutex;

    pub struct Ctrlr {
        port: Mutex<Box<dyn serialport::SerialPort>>,
    }

    impl Ctrlr {
        pub fn open(path: &str, baud: u32) -> Result<Ctrlr, String> {
            let sp = serialport::new(path, baud)
                .timeout(std::time::Duration::from_secs(1))
                .open()
                .map_err(|e| format!("LedCtrlr open failed: {}", e))?;
            Ok(Ctrlr { port: Mutex::new(sp) })
        }

        pub fn flush_initial(&self) {
            let mut ser = self.port.lock().unwrap();
            let _ = ser.write_all(b"\r");
            std::thread::sleep(std::time::Duration::from_millis(100));
            let mut sink = [0u8; 99];
            for _ in 0..5 {
                if ser.read(&mut sink).map(|n| n > 0).unwrap_or(false) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            let _ = ser.clear(serialport::ClearBuffer::Input);
        }

        /// Sends 'cmd\r', consumes the '.'-terminated ack line, then reads
        /// the '>'-terminated response body (doSendCommandToCtrlr).
        pub fn command(&self, cmd: &str, want_resp: bool) -> String {
            let mut ser = self.port.lock().unwrap();
            if ser.write_all(format!("{}\r", cmd).as_bytes()).is_err() {
                return String::new();
            }
            let mut ack = [0u8; 1];
            loop {
                match ser.read(&mut ack) {
                    Ok(1) => {
                        let ch = ack[0] as char;
                        if ch == '.' {
                            break;
                        }
                        if ch == '\0' {
                            tracing::warn!("No cmd response char from LedCtrlr for: {}", cmd);
                            break;
                        }
                        // '>' from a previous command is ignored; 'E' logged
                        if ch != '>' {
                            tracing::warn!("Unexpected LedCtrlr response char '{}' for: {}", ch, cmd);
                        }
                    }
                    _ => {
                        tracing::warn!("No cmd response char from LedCtrlr for: {}", cmd);
                        break;
                    }
                }
            }
            let mut body = String::new();
            if want_resp {
                loop {
                    match ser.read(&mut ack) {
                        Ok(1) => {
                            let ch = ack[0] as char;
                            if ch == '>' {
                                break;
                            }
                            if ch == '\0' {
                                tracing::warn!("Unexpected end of LedCtrlr response for: {}", cmd);
                                break;
                            }
                            body.push(ch);
                            if body.len() >= 99 {
                                tracing::warn!("Too-long LedCtrlr response for: {}", cmd);
                                break;
                            }
                        }
                        _ => break,
                    }
                }
            }
            body.trim().to_string()
        }

        pub fn send_bytes(&self, data: &[u8]) {
            let mut ser = self.port.lock().unwrap();
            if ser.write_all(data).is_err() {
                tracing::warn!("LedCtrlr pixel-data write failed");
            }
        }

        /// Writes one raw byte (the pixel-array terminator read).
        pub fn read_one(&self) -> Option<u8> {
            let mut buf = [0u8; 1];
            self.port.lock().unwrap().read(&mut buf).ok().map(|_| buf[0])
        }
    }
}

pub struct Strip {
    pub backend: StripBackend,
    /// LedCtrlr serial handle (LedCtrlr backend)
    ctrlr: Option<ledctrlr::Ctrlr>,
    /// SPI device handle (Spi backend)
    spi: Option<std::fs::File>,
    brightness: u8,
    order: String,
    #[allow(dead_code)] // kept for diagnostics
    spi_device: String,
}

impl Strip {
    pub fn new(count: usize, rows: usize) -> Strip {
        let (width, height) = if rows < 1 {
            (count, 1)
        } else {
            (count / rows.max(1), rows)
        };
        Strip {
            backend: StripBackend::Ansi {
                pixels: vec![0; count],
                width,
                height,
            },
            ctrlr: None,
            spi: None,
            brightness: 255,
            order: "GRB".to_string(),
            spi_device: String::new(),
        }
    }

    /// Backend selection per get_pixel_interface in Python: a configured
    /// serial LED controller wins, then WS2812-over-SPI, then ANSI
    /// terminal emulation.
    pub fn new_from_config(config: &Value, brightness: u8) -> Strip {
        let led = config.get("LED").cloned().unwrap_or(json!({}));
        let count = cfg_int(&led, "LED_COUNT", 0).max(0) as usize;
        let rows = cfg_int(&led, "LED_ROWS", 1).max(1) as usize;
        let order = led
            .get("LED_STRIP")
            .and_then(|v| v.as_str())
            .unwrap_or("GRB")
            .to_string();

        // serial LED controller (ledctrlr_leds.get_pixel_interface)
        let ctrlr_port = led
            .get("SERIAL_CTRLR_PORT")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        if let (Some(port), true) = (ctrlr_port, count > 0) {
            let baud = led
                .get("SERIAL_CTRLR_BAUD")
                .and_then(|v| v.as_u64())
                .unwrap_or(115200) as u32;
            match ledctrlr::Ctrlr::open(port, baud) {
                Ok(ctrlr) => {
                    ctrlr.flush_initial();
                    let version = ctrlr.command("V", true);
                    if version.contains("LED Controller") {
                        tracing::info!("Established LedCtrlr connection to: {}", version);
                    } else {
                        tracing::warn!("Unexpected first response from LedCtrlr: {}", version);
                    }
                    let max_resp = ctrlr.command("M", true);
                    if let Ok(max_leds) = max_resp.parse::<usize>() {
                        if count > max_leds {
                            tracing::warn!(
                                "Configured LED_COUNT ({}) is greater than LedCtrlr maximum ({})",
                                count, max_leds
                            );
                        }
                    } else {
                        tracing::warn!("Unable to parse LedCtrlr 'M' response as integer: {}", max_resp);
                    }
                    ctrlr.command(&format!("C {} {}", count, order), false);
                    let mut strip = Strip {
                        backend: StripBackend::LedCtrlr {
                            pixels: vec![0; count],
                            changed_count: 0,
                            last_changed_idx: 0,
                            same_run_end: -1,
                        },
                        ctrlr: Some(ctrlr),
                        spi: None,
                        brightness,
                        order,
                        spi_device: String::new(),
                    };
                    tracing::info!(
                        "LED: LedCtrlr via serial port ({}, {} baud, count={})",
                        port, baud, count
                    );
                    strip.set_brightness(brightness);
                    return strip;
                }
                Err(e) => tracing::warn!("LedCtrlr open failed; falling back: {}", e),
            }
        }

        // WS2812 over SPI when a spidev device exists (the rpi5-ws2812
        // path; only GPIO10/MOSI wiring is supported, as on Python's Pi 5)
        if count > 0 {
            let spi_dev = "/dev/spidev0.0";
            if std::path::Path::new(spi_dev).exists() {
                match std::fs::OpenOptions::new().write(true).open(spi_dev) {
                    Ok(f) => {
                        tracing::info!("LED: WS2812 via SPI ({}) count={}", spi_dev, count);
                        return Strip {
                            backend: StripBackend::Spi {
                                pixels: vec![0; count],
                                device: spi_dev.into(),
                            },
                            ctrlr: None,
                            spi: Some(f),
                            brightness,
                            order,
                            spi_device: spi_dev.into(),
                        };
                    }
                    Err(e) => tracing::warn!("SPI LED open failed; falling back to ANSI: {}", e),
                }
            }
        }

        if count > 0 {
            tracing::info!("LED: locally emulated via ANSI terminal ({} pixels)", count);
        }
        Strip::new(count, rows)
    }

    pub fn num_pixels(&self) -> usize {
        match &self.backend {
            StripBackend::Ansi { pixels, .. }
            | StripBackend::LedCtrlr { pixels, .. }
            | StripBackend::Spi { pixels, .. } => pixels.len(),
            StripBackend::None => 0,
        }
    }

    pub fn set_pixel_color(&mut self, i: usize, color: u32) {
        match &mut self.backend {
            StripBackend::Ansi { pixels, .. }
            | StripBackend::LedCtrlr { pixels, .. }
            | StripBackend::Spi { pixels, .. } => {
                if let Some(px) = pixels.get_mut(i) {
                    *px = color;
                }
            }
            StripBackend::None => {}
        }
        if let StripBackend::LedCtrlr {
            changed_count,
            last_changed_idx,
            same_run_end,
            pixels,
        } = &mut self.backend
        {
            *changed_count += 1;
            *last_changed_idx = i;
            if i == 0 {
                *same_run_end = 0;
            } else if i as isize == *same_run_end + 1
                && pixels.get(i).copied().unwrap_or(0)
                    == pixels.get(*same_run_end as usize).copied().unwrap_or(1)
            {
                *same_run_end = i as isize;
            } else {
                *same_run_end = -1;
            }
        }
    }

    pub fn get_pixel_color(&self, i: usize) -> u32 {
        match &self.backend {
            StripBackend::Ansi { pixels, .. }
            | StripBackend::LedCtrlr { pixels, .. }
            | StripBackend::Spi { pixels, .. } => pixels.get(i).copied().unwrap_or(0),
            StripBackend::None => 0,
        }
    }

    pub fn set_brightness(&mut self, brightness: u8) {
        self.brightness = brightness;
        if let Some(ctrlr) = &self.ctrlr {
            ctrlr.command(&format!("B {}", brightness), false);
        }
    }

    pub fn show(&mut self) {
        match &mut self.backend {
            StripBackend::Ansi { pixels, width, height } => {
                if pixels.is_empty() {
                    return; // nothing attached: don't paint the terminal
                }
                // ANSI row rendering (ANSI_leds.py show()); one row per line
                let mut out = String::new();
                for row in 0..*height {
                    let start = row * *width;
                    let end = (start + *width).min(pixels.len());
                    for &px in &pixels[start..end] {
                        let (r, g, b) = ((px >> 16) & 0xff, (px >> 8) & 0xff, px & 0xff);
                        // approximate the ANSI color classes with truecolor
                        out.push_str(&format!("\x1b[48;2;{};{};{}m \x1b[0m", r, g, b));
                    }
                    out.push_str("\x1b[K\n");
                }
                print!("\x1b[H{}", out);
            }
            StripBackend::LedCtrlr { pixels, changed_count, last_changed_idx, same_run_end } => {
                if let Some(ctrlr) = &self.ctrlr {
                    if *changed_count == 1 {
                        ctrlr.command(
                            &format!("P {} {:06X}", last_changed_idx, pixels[*last_changed_idx]),
                            false,
                        );
                    } else if *same_run_end == (pixels.len() as isize) - 1 {
                        ctrlr.command(&format!("F {:06X}", pixels[0]), false);
                    } else {
                        ctrlr.command("A", false);
                        let mut bytes = Vec::with_capacity(pixels.len() * 3);
                        for &px in pixels.iter() {
                            bytes.push(((px >> 16) & 0xFF) as u8);
                            bytes.push(((px >> 8) & 0xFF) as u8);
                            bytes.push((px & 0xFF) as u8);
                        }
                        ctrlr.send_bytes(&bytes);
                        if let Some(resp) = ctrlr.read_one() {
                            let ch = resp as char;
                            if ch == 'E' {
                                let err = ctrlr.command("L", true);
                                tracing::warn!("LedCtrlr error after pixel array: {}", err);
                            } else if ch != '>' && ch != '.' {
                                tracing::warn!("Unexpected LedCtrlr char after pixel array: '{}'", ch);
                            }
                        }
                    }
                    ctrlr.command("S", false); // show
                }
                *changed_count = 0;
                *same_run_end = -1;
            }
            StripBackend::Spi { pixels, .. } => {
                if let Some(f) = self.spi.as_ref() {
                    let bytes = ws2812_spi_bytes(pixels, self.brightness, &self.order);
                    use std::io::Write;
                    let mut f = f;
                    if f.write_all(&bytes).is_err() {
                        tracing::warn!("SPI LED write failed");
                    }
                }
            }
            StripBackend::None => {}
        }
    }
}

// -- effect plumbing --

/// Cancellation flag shared with the running effect task.
#[derive(Clone, Default)]
pub struct Terminator(Arc<AtomicBool>);

impl Terminator {
    pub fn terminate(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
    pub fn set_terminate(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// effect_delay(): no-op when terminated, otherwise sleeps; the caller
/// returns early after termination is flagged.  Blocking sleep: effects
/// run in a spawn_blocking task (Python ran them in greenlets).
pub fn effect_delay(ms: u64, term: &Terminator) -> Result<(), ()> {
    if term.terminate() {
        return Err(());
    }
    if ms > 0 {
        std::thread::sleep(std::time::Duration::from_millis(ms));
        if term.terminate() {
            return Err(());
        }
    }
    Ok(())
}

/// Runs an effect body off the calling thread: spawn_blocking inside a
/// Tokio runtime, a plain thread otherwise (tests, early startup).
fn spawn_effect_task(f: impl FnOnce() + Send + 'static) {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            handle.spawn_blocking(f);
        }
        Err(_) => {
            std::thread::spawn(f);
        }
    }
}

// -- effects (rh_led_handler_strip) --

pub fn led_on(strip: &mut Strip, color: u32, pattern: &Value, offset: usize) {
    let is_solid = pattern.is_null();
    let pat: Vec<usize> = pattern
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_u64().map(|x| x as usize)).collect())
        .unwrap_or_default();
    let n = strip.num_pixels();
    for i in 0..n {
        if is_solid {
            strip.set_pixel_color(i, color);
        } else if pat.len() == 2 {
            let patternlength = pat[0] + pat[1];
            if (i + offset) % patternlength < pat[0] {
                strip.set_pixel_color(i, color);
            } else {
                strip.set_pixel_color(i, ColorVal::NONE);
            }
        }
    }
    strip.show();
}

pub fn led_off(strip: &mut Strip) {
    led_on(strip, ColorVal::NONE, &Value::Null, 0);
}

fn get_u64(args: &Value, key: &str, default: u64) -> u64 {
    args.get(key).and_then(|v| v.as_u64()).unwrap_or(default)
}
fn get_f64(args: &Value, key: &str, default: f64) -> f64 {
    args.get(key).and_then(|v| v.as_f64()).unwrap_or(default)
}
fn get_color(args: &Value, key: &str, default: u32) -> u32 {
    args.get(key).and_then(|v| v.as_u64()).map(|v| v as u32).unwrap_or(default)
}

fn show_color(strip: &mut Strip, args: &Value, _t: &Terminator) {
    let color = get_color(args, "color", ColorVal::WHITE);
    let pattern = args.get("pattern").cloned().unwrap_or(Value::Null);
    led_on(strip, color, &pattern, 0);
}

fn clear(strip: &mut Strip, _args: &Value, _t: &Terminator) {
    led_off(strip);
}

fn chase(strip: &mut Strip, args: &Value, t: &Terminator) {
    let color = get_color(args, "color", ColorVal::WHITE);
    let pattern = args
        .get("pattern")
        .cloned()
        .unwrap_or_else(|| pattern(&[1, 2]));
    let speed_delay = get_u64(args, "speedDelay", 50);
    let iterations = get_u64(args, "iterations", 5);
    let pat_len = pattern
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_u64()).sum::<u64>() as usize)
        .unwrap_or(1);
    led_off(strip);
    for i in 0..iterations * pat_len as u64 {
        led_on(strip, color, &pattern, i as usize);
        if effect_delay(speed_delay, t).is_err() {
            return;
        }
    }
}

fn color_wheel(pos: u32) -> u32 {
    if pos < 85 {
        color(pos * 3, 255 - pos * 3, 0)
    } else if pos < 170 {
        let pos = pos - 85;
        color(255 - pos * 3, 0, pos * 3)
    } else {
        let pos = pos - 170;
        color(0, pos * 3, 255 - pos * 3)
    }
}

fn rainbow(strip: &mut Strip, _args: &Value, _t: &Terminator) {
    let n = strip.num_pixels() as u32;
    if n == 0 {
        return;
    }
    for i in 0..n {
        strip.set_pixel_color(i as usize, color_wheel((i * 256 / n) & 255));
    }
    strip.show();
}

fn rainbow_cycle(strip: &mut Strip, args: &Value, t: &Terminator) {
    let n = strip.num_pixels() as u32;
    if n == 0 {
        return;
    }
    let mut wait_ms = get_u64(args, "wait_ms", 2);
    if wait_ms == 0 {
        wait_ms = 2;
    }
    loop {
        for j in 0..256u32 {
            for i in 0..n {
                strip.set_pixel_color(i as usize, color_wheel((i * 256 / n + j) & 255));
            }
            strip.show();
            if effect_delay(wait_ms, t).is_err() {
                return;
            }
        }
    }
}

fn color_wipe(strip: &mut Strip, args: &Value, t: &Terminator) {
    let color = get_color(args, "color", ColorVal::WHITE);
    let n = strip.num_pixels();
    if n == 0 {
        return;
    }
    let speed_delay = get_f64(args, "speedDelay", 256.0) / n as f64;
    for i in 0..n {
        strip.set_pixel_color(i, color);
        strip.show();
        if effect_delay(speed_delay as u64, t).is_err() {
            return;
        }
    }
}

pub fn dim(color: u32, decay: f64) -> u32 {
    let r = (color & 0x00ff_0000) >> 16;
    let g = (color & 0x0000_ff00) >> 8;
    let b = color & 0x0000_00ff;
    let r = if r <= 1 { 0 } else { (r as f64 * decay) as u32 };
    let g = if g <= 1 { 0 } else { (g as f64 * decay) as u32 };
    let b = if b <= 1 { 0 } else { (b as f64 * decay) as u32 };
    crate::led::color(r.min(255), g.min(255), b.min(255))
}

fn fade(strip: &mut Strip, args: &Value, t: &Terminator) {
    let color = get_color(args, "color", ColorVal::WHITE);
    let pattern = args.get("pattern").cloned().unwrap_or(Value::Null);
    let steps = get_u64(args, "steps", 25);
    let speed_delay = get_u64(args, "speedDelay", 10);
    let on_time = get_u64(args, "onTime", 250);
    let mut off_time = get_u64(args, "offTime", 250);
    let iterations = get_u64(args, "iterations", 1);
    let out_steps = get_u64(args, "outSteps", steps);

    led_off(strip);
    // never exceed 3Hz (prevent seizures)
    off_time = ((333u64).saturating_sub(steps * speed_delay + out_steps * speed_delay + on_time))
        .min(off_time);

    for _ in 0..iterations {
        // fade in
        if steps > 0 {
            led_off(strip);
            for j in 0..steps {
                let c = dim(color, j as f64 / steps as f64);
                led_on(strip, c, &pattern, 0);
                strip.show();
                if effect_delay(speed_delay, t).is_err() {
                    return;
                }
            }
            led_on(strip, color, &pattern, 0);
            if effect_delay(on_time, t).is_err() {
                return;
            }
        }
        // fade out
        if out_steps > 0 {
            led_on(strip, color, &pattern, 0);
            for j in (1..=out_steps).rev() {
                let c = dim(color, j as f64 / out_steps as f64);
                led_on(strip, c, &pattern, 0);
                strip.show();
                if effect_delay(speed_delay, t).is_err() {
                    return;
                }
            }
            led_off(strip);
        }
        if effect_delay(off_time, t).is_err() {
            return;
        }
    }
}

fn sparkle(strip: &mut Strip, args: &Value, t: &Terminator) {
    let color = get_color(args, "color", ColorVal::WHITE);
    let chance = get_f64(args, "chance", 1.0);
    let decay = get_f64(args, "decay", 0.95);
    let speed_delay = get_u64(args, "speedDelay", 100);
    let iterations = get_u64(args, "iterations", 100);
    let n = strip.num_pixels();
    if n == 0 {
        return;
    }
    let decay_steps = if decay != 0.0 {
        (0.00390625f64.ln() / decay.ln()).ceil() as u64
    } else {
        0
    };
    led_off(strip);
    // deterministic pseudo-random per tick (sparkle is decorative)
    let mut seed = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(1))
    | 1;
    for i in 0..iterations + decay_steps {
        for j in 0..n {
            let c = strip.get_pixel_color(j);
            strip.set_pixel_color(j, dim(c, decay));
        }
        if i < iterations {
            for px in 0..n {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let r = ((seed >> 33) as f64 / (u64::MAX >> 33) as f64) as f64;
                if r < chance / n as f64 {
                    strip.set_pixel_color(px, color);
                }
            }
        }
        strip.show();
        if effect_delay(speed_delay, t).is_err() {
            return;
        }
    }
}

fn meteor(strip: &mut Strip, args: &Value, t: &Terminator) {
    let color = get_color(args, "color", ColorVal::WHITE);
    let meteor_size = get_u64(args, "meteorSize", 10) as usize;
    let decay = get_f64(args, "decay", 0.75);
    let random_decay = args.get("randomDecay").map(|v| v.as_bool().unwrap_or(true)).unwrap_or(true);
    let speed_delay = get_u64(args, "speedDelay", 1);
    let n = strip.num_pixels();
    if n == 0 {
        return;
    }
    led_off(strip);
    let mut seed = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(1))
    | 1;
    for i in 0..(n * 2) {
        for j in 0..n {
            let roll = {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                ((seed >> 33) as i64).rem_euclid(100) >= 50
            };
            if !random_decay || roll {
                let c = strip.get_pixel_color(j);
                strip.set_pixel_color(j, dim(c, decay));
            }
        }
        for j in 0..meteor_size {
            if i.checked_sub(j).map(|v| v < n).unwrap_or(false) {
                strip.set_pixel_color(i - j, color);
            }
        }
        strip.show();
        if effect_delay(speed_delay, t).is_err() {
            return;
        }
    }
}

fn larson_scanner(strip: &mut Strip, args: &Value, t: &Terminator) {
    let num_pixels = strip.num_pixels();
    if num_pixels == 0 {
        return;
    }
    let color = get_color(args, "color", ColorVal::WHITE);
    let eye_size_default = if num_pixels > 20 { 4 } else { (num_pixels / 8).max(1) };
    let eye_size = get_u64(args, "eyeSize", eye_size_default as u64) as usize;
    let speed_delay_default = if num_pixels > 20 { 256 } else { 320 };
    let speed_delay = (get_f64(args, "speedDelay", speed_delay_default as f64) / num_pixels as f64) as u64;
    let return_delay = get_u64(args, "returnDelay", 50);
    let iterations = get_u64(args, "iterations", 3);

    led_off(strip);
    for _k in 0..iterations {
        for i in 0..num_pixels.saturating_sub(eye_size + 1) {
            if i > 0 {
                strip.set_pixel_color(i - 1, ColorVal::NONE);
            }
            strip.set_pixel_color(i, dim(color, 0.25));
            for j in 0..eye_size {
                strip.set_pixel_color(i + j + 1, color);
            }
            strip.set_pixel_color(i + eye_size + 1, dim(color, 0.25));
            strip.show();
            if effect_delay(speed_delay, t).is_err() {
                return;
            }
        }
        if effect_delay(return_delay, t).is_err() {
            return;
        }
        for i in (0..num_pixels.saturating_sub(eye_size + 1)).rev() {
            if i + eye_size + 2 < num_pixels {
                strip.set_pixel_color(i + eye_size + 2, ColorVal::NONE);
            }
            strip.set_pixel_color(i, dim(color, 0.25));
            for j in 0..eye_size {
                strip.set_pixel_color(i + j + 1, color);
            }
            strip.set_pixel_color(i + eye_size + 1, dim(color, 0.25));
            strip.show();
            if effect_delay(speed_delay, t).is_err() {
                return;
            }
        }
        if effect_delay(return_delay, t).is_err() {
            return;
        }
    }
}

// -- character effects (rh_led_handler_character) --
//
// Port of src/server/bundled_plugins/rh_led_handler_character/__init__.py.
// Pillow renders the text with the two bundled RotorHazardPanel TTF fonts;
// fontdue rasterises the same files at the same 8/16 px sizes, producing the
// same pixel grids as Pillow.  The panel image is built with the same
// dimensions/rotation/serpentine mapping as getPanelImg/setPixels.

/// Python Config.get(..., as_int=True): accepts numbers, numeric strings and
/// the JSON booleans the config stores (INVERTED_PANEL_ROWS).
fn cfg_int(section: &Value, key: &str, default: i64) -> i64 {
    match section.get(key) {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(default),
        Some(Value::String(s)) => s
            .trim()
            .parse::<i64>()
            .ok()
            .or_else(|| match s.trim().to_ascii_lowercase().as_str() {
                "true" => Some(1),
                "false" => Some(0),
                _ => None,
            })
            .unwrap_or(default),
        Some(Value::Bool(b)) => {
            if *b {
                1
            } else {
                0
            }
        }
        _ => default,
    }
}

fn panel_cfg_int(config: &Value, key: &str, default: i64) -> i64 {
    config
        .get("LED")
        .map(|led| cfg_int(led, key, default))
        .unwrap_or(default)
}

/// convertColor(color) in rh_led_handler_character: splits a packed 0xRRGGBB
/// value into Pillow's `(r, g, b)` fill tuple.
pub fn convert_color(color: u32) -> (u8, u8, u8) {
    ((color >> 16) as u8, ((color >> 8) % 256) as u8, (color % 256) as u8)
}

/// The bundled panel fonts (the same files the Python plugin passes to
/// ImageFont.truetype). Parsed once and cached.
fn panel_font(size: u32) -> Option<&'static fontdue::Font> {
    static FONT8: OnceLock<Option<fontdue::Font>> = OnceLock::new();
    static FONT16: OnceLock<Option<fontdue::Font>> = OnceLock::new();
    let cell = if size == 8 { &FONT8 } else { &FONT16 };
    cell.get_or_init(|| {
        let name = if size == 8 {
            "fonts/RotorHazardPanel8.ttf"
        } else {
            "fonts/RotorHazardPanel16.ttf"
        };
        let bytes = crate::assets::StaticAssets::get(name)?.data.to_vec();
        fontdue::Font::from_bytes(bytes, fontdue::FontSettings::default()).ok()
    })
    .as_ref()
}

/// RGB image buffer (Pillow Image.new('RGB', [width, height])).
#[derive(Clone, PartialEq)]
pub struct Panel {
    pub width: usize,
    pub height: usize,
    /// Row-major `[r, g, b]` pixels.
    pub pixels: Vec<[u8; 3]>,
}

impl Panel {
    pub fn new(width: usize, height: usize) -> Panel {
        Panel {
            width,
            height,
            pixels: vec![[0, 0, 0]; width * height],
        }
    }

    /// Pixel with Pillow's negative-index wrap-around; black when outside the
    /// image (Python raises IndexError there).
    fn get(&self, x: i64, y: i64) -> [u8; 3] {
        let mut x = x;
        let mut y = y;
        if x < 0 {
            x += self.width as i64;
        }
        if y < 0 {
            y += self.height as i64;
        }
        if x < 0 || y < 0 || x >= self.width as i64 || y >= self.height as i64 {
            return [0, 0, 0];
        }
        self.pixels[y as usize * self.width + x as usize]
    }

    /// Image.rotate(angle, expand=True): multiples of 90 degrees,
    /// counter-clockwise for positive angles, as Pillow defines it.
    pub fn rotate(&self, degrees: i32) -> Panel {
        let q = (((degrees % 360) + 360) % 360) / 90;
        match q {
            1 => {
                let mut out = Panel::new(self.height, self.width);
                for y in 0..self.height {
                    for x in 0..self.width {
                        out.pixels[(self.width - 1 - x) * out.width + y] =
                            self.pixels[y * self.width + x];
                    }
                }
                out
            }
            2 => {
                let mut out = Panel::new(self.width, self.height);
                for y in 0..self.height {
                    for x in 0..self.width {
                        out.pixels[(self.height - 1 - y) * out.width + (self.width - 1 - x)] =
                            self.pixels[y * self.width + x];
                    }
                }
                out
            }
            3 => {
                let mut out = Panel::new(self.height, self.width);
                for y in 0..self.height {
                    for x in 0..self.width {
                        out.pixels[x * out.width + (self.height - 1 - y)] =
                            self.pixels[y * self.width + x];
                    }
                }
                out
            }
            _ => self.clone(),
        }
    }

    /// draw.rectangle((0, 0, width, height), fill=(0, 0, 0)): clear the panel.
    fn clear(&mut self) {
        for px in &mut self.pixels {
            *px = [0, 0, 0];
        }
    }
}

/// getPanelImg(strip, config): panel buffer sized from LED_COUNT / LED_ROWS;
/// PANEL_ROTATE swaps the axes when it is odd.
pub fn get_panel_img(config: &Value) -> Panel {
    let rows = panel_cfg_int(config, "LED_ROWS", 1).max(1);
    let count = panel_cfg_int(config, "LED_COUNT", 0);
    let panel_w = count / rows;
    let panel_h = rows;
    let (width, height) = if panel_cfg_int(config, "PANEL_ROTATE", 0) % 2 != 0 {
        (panel_h, panel_w)
    } else {
        (panel_w, panel_h)
    };
    Panel::new(width.max(0) as usize, height.max(0) as usize)
}

/// Pillow `font.getbbox(text)` width: the right edge of the text box is the
/// text's advance width (the effects only use `w`; `h` is overwritten with
/// the font height before use).
fn text_width(font: &fontdue::Font, px: f32, text: &str) -> i32 {
    let mut w = 0.0f32;
    for ch in text.chars() {
        w += font.metrics(ch, px).advance_width;
    }
    w.round() as i32
}

/// draw.text((x, y), text, font=font, fill=color): default anchor "la" (left
/// ascender), so the glyph baseline sits at `y + ascent`.
fn draw_text(
    panel: &mut Panel,
    x: i32,
    y: i32,
    text: &str,
    font: &fontdue::Font,
    px: f32,
    fill: (u8, u8, u8),
) {
    let ascent = font
        .horizontal_line_metrics(px)
        .map(|m| m.ascent.round() as i32)
        .unwrap_or(px as i32);
    let baseline = y + ascent;
    let mut pen = x as f32;
    for ch in text.chars() {
        let (m, bitmap) = font.rasterize(ch, px);
        let gx = pen.round() as i32 + m.xmin;
        let gy = baseline - (m.ymin + m.height as i32);
        for row in 0..m.height {
            for col in 0..m.width {
                let alpha = bitmap[row * m.width + col];
                if alpha == 0 {
                    continue;
                }
                let px_x = gx + col as i32;
                let px_y = gy + row as i32;
                if px_x < 0
                    || px_y < 0
                    || px_x >= panel.width as i32
                    || px_y >= panel.height as i32
                {
                    continue;
                }
                let idx = px_y as usize * panel.width + px_x as usize;
                let bg = panel.pixels[idx];
                if alpha == 255 {
                    panel.pixels[idx] = [fill.0, fill.1, fill.2];
                } else {
                    let a = alpha as u32;
                    let na = 255 - a;
                    panel.pixels[idx] = [
                        ((bg[0] as u32 * na + fill.0 as u32 * a + 127) / 255) as u8,
                        ((bg[1] as u32 * na + fill.1 as u32 * a + 127) / 255) as u8,
                        ((bg[2] as u32 * na + fill.2 as u32 * a + 127) / 255) as u8,
                    ];
                }
            }
        }
        pen += m.advance_width;
    }
}

/// setPixels(strip, img, panel_w, config): streams the rotated image onto the
/// strip; INVERTED_PANEL_ROWS reverses the even rows.
pub fn set_pixels(strip: &mut Strip, img: &Panel, panel_w: usize, config: &Value) {
    let inverted = panel_cfg_int(config, "INVERTED_PANEL_ROWS", 0) != 0;
    let mut pos = 0usize;
    for row in 0..img.height {
        for col in 0..img.width {
            if pos >= strip.num_pixels() {
                return;
            }
            let c = if inverted && row % 2 == 0 {
                (panel_w as i64 - 1) - col as i64
            } else {
                col as i64
            };
            let px = img.get(c, row as i64);
            strip.set_pixel_color(pos, color(px[0] as u32, px[1] as u32, px[2] as u32));
            pos += 1;
        }
    }
}

/// clearPixels(strip): turns every pixel off.
#[allow(dead_code)]
pub fn clear_pixels(strip: &mut Strip) {
    for i in 0..strip.num_pixels() {
        strip.set_pixel_color(i, ColorVal::NONE);
    }
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn color_u32(v: &Value) -> Option<u32> {
    match v {
        Value::Number(n) => n
            .as_u64()
            .or_else(|| n.as_f64().map(|f| f as u64))
            .map(|x| x as u32),
        Value::String(s) => {
            let hex = s.trim().trim_start_matches('#');
            u32::from_str_radix(hex, 16).ok()
        }
        _ => None,
    }
}

/// `if 'color' in args and args['color']: convertColor(args['color']) else WHITE`.
fn color_arg(args: &Value) -> (u8, u8, u8) {
    match args.get("color") {
        Some(v) if truthy(v) => convert_color(color_u32(v).unwrap_or(0)),
        _ => convert_color(ColorVal::WHITE),
    }
}

/// Python `str(...)` for scalars (None in a leaderboard row renders "None").
fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => {
            if *b {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Value::Null => "None".to_string(),
        other => other.to_string(),
    }
}

/// Race state snapshot the character effects read through RHAPI
/// (RHAPI.race.results / .status and manager.getDisplayColor -> RHRace).
#[derive(Clone, Default)]
pub struct LedSnapshot {
    pub race_status: i64,
    pub results: Option<Value>,
    pub seat_colors: Vec<u32>,
    pub pilot_colors: HashMap<i64, u32>,
    pub led_color_mode: i64,
}

fn parse_hex_color(s: &str) -> Option<u32> {
    let hex = s.trim().trim_start_matches('#');
    if hex.is_empty() {
        return None;
    }
    u32::from_str_radix(hex, 16).ok()
}

impl LedSnapshot {
    /// Builds the snapshot from the live server state (RHRace.updateSeatColors,
    /// get_results and get_seat_color).
    pub fn from_state(state: &SharedState) -> LedSnapshot {
        let (race_status, current_heat, node_pilots) = {
            let race = state.race.lock().unwrap();
            (race.race_status, race.current_heat, race.node_pilots.clone())
        };
        let results = crate::socket::build_current_leaderboard_for(state)
            .get("current")
            .and_then(|c| c.get("leaderboard"))
            .cloned();
        let led_color_mode = crate::db::get_config_value(state, "LED", "ledColorMode")
            .and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
            })
            .unwrap_or(0);
        let practice = current_heat.is_none();
        // updateSeatColors: practice mode has no pilot colours
        let mode = if practice && led_color_mode == 1 {
            0
        } else {
            led_color_mode
        };
        let palette = crate::payloads::seat_colors(state);
        let seats = state.node_count();

        let mut pilot_ids: Vec<i64> = Vec::new();
        if mode == 1 {
            pilot_ids.extend(node_pilots.iter().flatten().copied());
        }
        if led_color_mode == 1 {
            if let Some(by_race) = results
                .as_ref()
                .and_then(|r| r.get("by_race_time"))
                .and_then(|v| v.as_array())
            {
                pilot_ids.extend(
                    by_race
                        .iter()
                        .filter_map(|l| l.get("pilot_id").and_then(|v| v.as_i64())),
                );
            }
        }
        pilot_ids.sort();
        pilot_ids.dedup();
        let mut pilot_colors: HashMap<i64, u32> = HashMap::new();
        if !pilot_ids.is_empty() {
            crate::db::with_db(state, |conn| {
                for pid in pilot_ids {
                    let hex: Option<String> = conn
                        .query_row("SELECT color FROM pilot WHERE id = ?1", [pid], |r| r.get(0))
                        .ok();
                    if let Some(c) = hex.as_deref().and_then(parse_hex_color) {
                        pilot_colors.insert(pid, c);
                    }
                }
            });
        }
        let freqs: Vec<f64> = if mode == 2 {
            crate::db::with_db(state, |conn| {
                let profile_id = crate::db::current_profile_id(conn);
                crate::db::profile_frequencies(conn, profile_id)
                    .into_iter()
                    .map(|(_, _, f)| f as f64)
                    .collect()
            })
        } else {
            Vec::new()
        };

        let mut seat_colors: Vec<u32> = Vec::with_capacity(seats);
        for i in 0..seats {
            let pilot = node_pilots.get(i).copied().flatten();
            let mut color = 0xffffffu32;
            if !practice && pilot.is_none() {
                color = 0x222222;
            } else if mode == 0 {
                let idx = i % palette.len().max(1);
                color = palette
                    .get(idx)
                    .and_then(|s| parse_hex_color(s))
                    .unwrap_or(0xffffff);
            } else if mode == 1 {
                color = pilot
                    .and_then(|pid| pilot_colors.get(&pid).copied())
                    .unwrap_or(0xffffff);
            } else if mode == 2 {
                let f = freqs.get(i).copied().unwrap_or(0.0);
                color = if f <= 5672.0 {
                    0xffffff
                } else if f <= 5711.0 {
                    0xff0000
                } else if f <= 5750.0 {
                    0xff8000
                } else if f <= 5789.0 {
                    0xffff00
                } else if f <= 5829.0 {
                    0x00ff00
                } else if f <= 5867.0 {
                    0x0000ff
                } else if f <= 5906.0 {
                    0x8000ff
                } else {
                    0xff0080
                };
            }
            seat_colors.push(color);
        }
        LedSnapshot {
            race_status,
            results,
            seat_colors,
            pilot_colors,
            led_color_mode,
        }
    }

    /// manager.getDisplayColor(seat_index, from_result): LED.ledColorMode 1
    /// takes the pilot colour from the leaderboard, otherwise the seat colour.
    pub fn get_display_color(&self, node: usize, from_result: bool) -> u32 {
        if from_result && self.led_color_mode == 1 {
            if let Some(by_race) = self
                .results
                .as_ref()
                .and_then(|r| r.get("by_race_time"))
                .and_then(|v| v.as_array())
            {
                for line in by_race {
                    if line.get("node").and_then(|v| v.as_i64()) == Some(node as i64) {
                        if let Some(pid) = line.get("pilot_id").and_then(|v| v.as_i64()) {
                            if let Some(c) = self.pilot_colors.get(&pid) {
                                return *c;
                            }
                        }
                    }
                }
            }
        }
        self.seat_colors.get(node).copied().unwrap_or(0xffffff)
    }
}

/// Context handed to the character effects: the config plus the race snapshot.
pub struct CharContext<'a> {
    pub config: &'a Value,
    pub snapshot: Option<&'a LedSnapshot>,
}

/// printCharacter(args): renders the text centred on the panel using the
/// 16px font when it fits (w <= panel width - 1), otherwise the 8px font.
pub fn print_character(strip: &mut Strip, args: &Value, _term: &Terminator, config: &Value) {
    let Some(text_val) = args.get("text") else {
        return;
    };
    let text = py_str(text_val);
    let fill = color_arg(args);
    let mut panel = get_panel_img(config);
    let mut use_small = true;
    let mut font_size = 8u32;
    let mut px = 8.0f32;
    let mut w = 0i32;
    let mut h = 8i32;
    if panel.height >= 16 {
        if let Some(font) = panel_font(16) {
            w = text_width(font, 16.0, &text);
            if w <= panel.width as i32 - 1 {
                use_small = false;
                font_size = 16;
                px = 16.0;
                h = 16;
            }
        }
    }
    if use_small {
        if let Some(font) = panel_font(8) {
            w = text_width(font, 8.0, &text);
        }
    }
    let Some(font) = panel_font(font_size) else {
        return;
    };
    let x = (panel.width as i32 - w) / 2;
    let y = (panel.height as i32 - h) / 2;
    draw_text(&mut panel, x, y, &text, font, px, fill);
    let rotate = 90 * panel_cfg_int(config, "PANEL_ROTATE", 0) as i32;
    let img = panel.rotate(rotate);
    set_pixels(strip, &img, panel.width, config);
    strip.show();
}

/// dataHandler(args): resolves the requested datum (lap number, lap time,
/// position, heat id, message or staging countdown) to `text` and prints it.
pub fn data_handler(strip: &mut Strip, args: &Value, term: &Terminator, ctx: &CharContext) {
    let Some(data) = args.get("data").and_then(|v| v.as_str()) else {
        return;
    };
    let mut args = args.clone();
    if !args.is_object() {
        return;
    }
    let mut text: Option<Value> = None;
    match data {
        "staging" => {
            args["time"] = json!(0);
            let hide = args.get("hide_stage_timer").map(truthy).unwrap_or(false);
            if !hide {
                let start_time = args
                    .get("pi_starts_at_s")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                while crate::state::monotonic() < start_time {
                    let diff = start_time - crate::state::monotonic();
                    let diff_to_s = diff % 1.0;
                    if diff != 0.0 {
                        if effect_delay((diff_to_s * 1000.0) as u64, term).is_err() {
                            return;
                        }
                        args["text"] = json!(diff as i64);
                        print_character(strip, &args, term, ctx.config);
                    } else {
                        break;
                    }
                }
            } else {
                args["text"] = json!("X");
                print_character(strip, &args, term, ctx.config);
            }
            // Python falls through to the final printCharacter(args) here
            print_character(strip, &args, term, ctx.config);
            return;
        }
        "lap_number" => {
            let lap_number = args
                .pointer("/lap/lap_number")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            if lap_number > 0 {
                text = Some(json!(lap_number));
            } else {
                return;
            }
        }
        "lap_time" => {
            let lap_time = args
                .pointer("/lap/lap_time")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            text = Some(json!(format!("{:.1}", lap_time / 1000.0)));
        }
        "position" => {
            let result = match args.get("results") {
                Some(v) if truthy(v) => Some(v.clone()),
                _ => ctx.snapshot.and_then(|s| s.results.clone()),
            };
            let Some(result) = result else {
                return;
            };
            let Some(primary) = result
                .pointer("/meta/primary_leaderboard")
                .and_then(|v| v.as_str())
            else {
                return;
            };
            let Some(leaderboard) = result.get(primary).and_then(|v| v.as_array()) else {
                return;
            };
            if leaderboard.is_empty() {
                return;
            }
            let node_index = args
                .get("node_index")
                .and_then(|v| v.as_i64())
                .unwrap_or(-1);
            for line in leaderboard {
                if line.get("node").and_then(|v| v.as_i64()) == Some(node_index) {
                    text = Some(line.get("position").cloned().unwrap_or(Value::Null));
                    break;
                }
            }
        }
        "heat_id" => text = Some(args.get("heat_id").cloned().unwrap_or(Value::Null)),
        "message" => text = Some(args.get("message").cloned().unwrap_or(Value::Null)),
        _ => {}
    }
    if let Some(t) = text {
        args["text"] = t;
    }
    print_character(strip, &args, term, ctx.config);
}

/// scrollText(args): scrolls the message (or lap_time_formatted) across the
/// panel, one 10 ms frame per pixel column.
pub fn scroll_text(strip: &mut Strip, args: &Value, term: &Terminator, ctx: &CharContext) {
    let data = args.get("data").and_then(|v| v.as_str()).unwrap_or("");
    let text = match data {
        "message" => py_str(args.get("message").unwrap_or(&Value::Null)),
        "lap_time" => py_str(
            args.pointer("/lap/lap_time_formatted")
                .unwrap_or(&Value::Null),
        ),
        _ => return,
    };
    let fill = color_arg(args);
    let mut panel = get_panel_img(ctx.config);
    let (font_size, px, h) = if panel.height >= 16 {
        (16u32, 16.0f32, 16i32)
    } else {
        (8u32, 8.0f32, 8i32)
    };
    let Some(font) = panel_font(font_size) else {
        return;
    };
    let w = text_width(font, px, &text);
    let draw_y = (panel.height as i32 - h) / 2;
    let panel_w = panel.width as i32;
    for i in (-panel_w)..(w + panel_w) {
        scroll_frame(
            strip,
            &mut panel,
            i,
            &text,
            font,
            px,
            draw_y,
            fill,
            ctx.config,
        );
        if effect_delay(10, term).is_err() {
            return;
        }
    }
}

/// One frame of the scrollText loop: clear the panel, draw the text at x = -i,
/// rotate, stream to the strip and show it.
#[allow(clippy::too_many_arguments)]
fn scroll_frame(
    strip: &mut Strip,
    panel: &mut Panel,
    i: i32,
    text: &str,
    font: &fontdue::Font,
    px: f32,
    draw_y: i32,
    fill: (u8, u8, u8),
    config: &Value,
) {
    panel.clear();
    draw_text(panel, -i, draw_y, text, font, px, fill);
    let rotate = 90 * panel_cfg_int(config, "PANEL_ROTATE", 0) as i32;
    let img = panel.rotate(rotate);
    set_pixels(strip, &img, panel.width, config);
    strip.show();
}

/// multiLapGrid(args): 4-seat grid (top-left, top-right, bottom-left,
/// bottom-right in sorted active-node order) for LED panels >= 16 rows.
pub fn multi_lap_grid(strip: &mut Strip, _args: &Value, _term: &Terminator, ctx: &CharContext) {
    let Some(snapshot) = ctx.snapshot else {
        return;
    };
    let Some(result) = &snapshot.results else {
        return;
    };
    let Some(primary) = result
        .pointer("/meta/primary_leaderboard")
        .and_then(|v| v.as_str())
    else {
        return;
    };
    let leaderboard = match result.get(primary).and_then(|v| v.as_array()) {
        Some(l) if !l.is_empty() => l,
        _ => return,
    };
    let mut panel = get_panel_img(ctx.config);
    if panel.height < 16 {
        return;
    }
    let half_height = panel.height as f64 / 2.0;
    let half_width = panel.width as f64 / 2.0;
    let (font_size, px, font_h) = if panel.height >= 32 {
        (16u32, 16.0f32, 16i32)
    } else {
        (8u32, 8.0f32, 8i32)
    };
    let Some(font) = panel_font(font_size) else {
        return;
    };
    let mut active_nodes: Vec<i64> = leaderboard
        .iter()
        .filter_map(|l| l.get("node").and_then(|v| v.as_i64()))
        .collect();
    active_nodes.sort();
    for line in leaderboard {
        let node = match line.get("node").and_then(|v| v.as_i64()) {
            Some(n) => n,
            None => continue,
        };
        let idx = match active_nodes.iter().position(|&n| n == node) {
            Some(i) => i,
            None => continue,
        };
        // Upstream fix: active_nodes.index(line['node']) < 4 (not node < 4).
        if idx >= 4 {
            continue;
        }
        let laps = line.get("laps").and_then(|v| v.as_i64()).unwrap_or(0);
        let text = if laps != 0 {
            if laps <= 19 {
                laps.to_string()
            } else {
                "+".to_string()
            }
        } else if snapshot.race_status == 2 {
            // RaceStatus.DONE
            laps.to_string()
        } else {
            // first callsign character
            line.get("callsign")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .chars()
                .next()
                .map(|c| c.to_string())
                .unwrap_or_default()
        };
        let w = text_width(font, px, &text);
        let h = font_h;
        let fill = convert_color(snapshot.get_display_color(node as usize, true));
        let x_off = (half_width - w as f64) / 2.0;
        let y_off = (half_height - h as f64) / 2.0;
        let (pos_x, pos_y) = match idx {
            0 => (x_off as i32, y_off as i32),
            1 => ((x_off + half_width) as i32, y_off as i32),
            2 => (x_off as i32, (y_off + half_height) as i32),
            _ => ((x_off + half_width) as i32, (y_off + half_height) as i32),
        };
        draw_text(&mut panel, pos_x + 1, pos_y, &text, font, px, fill);
    }
    let rotate = 90 * panel_cfg_int(ctx.config, "PANEL_ROTATE", 0) as i32;
    let img = panel.rotate(rotate);
    set_pixels(strip, &img, panel.width, ctx.config);
    strip.show();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strip(n: usize) -> Strip {
        Strip::new(n, 1)
    }

    #[test]
    fn color_packing() {
        assert_eq!(color(255, 0, 0), 0x00ff_0000);
        assert_eq!(color(0, 255, 0), 0x0000_ff00);
        assert_eq!(color(0, 0, 255), 0x0000_00ff);
        assert_eq!(color(1, 2, 3), 0x010203);
        assert_eq!(ColorVal::WHITE, 0x00ff_ffff);
        assert_eq!(ColorVal::NONE, 0);
    }

    #[test]
    fn dim_fades_and_floor_zeroes() {
        assert_eq!(dim(ColorVal::WHITE, 1.0), ColorVal::WHITE);
        assert_eq!(dim(ColorVal::WHITE, 0.5), color(127, 127, 127)); // 127.5 truncates
        // components of 1 or less become zero (Python: 0 if r <= 1)
        assert_eq!(dim(color(1, 2, 1), 0.5), color(0, 1, 0));
        assert_eq!(dim(ColorVal::NONE, 0.5), 0);
    }

    #[test]
    fn color_wheel_boundaries_match_python() {
        // pos<85: red->green ramp; 85..170 green->blue; 170..255 blue->red
        assert_eq!(color_wheel(0), color(0, 255, 0));
        assert_eq!(color_wheel(84), color(252, 3, 0));
        assert_eq!(color_wheel(85), color(255, 0, 0));
        assert_eq!(color_wheel(169), color(3, 0, 252));
        assert_eq!(color_wheel(170), color(0, 0, 255));
        assert_eq!(color_wheel(255), color(0, 255, 0));
    }

    #[test]
    fn led_on_solid_and_patterns() {
        let mut s = strip(8);
        led_on(&mut s, ColorVal::RED, &Value::Null, 0);
        for i in 0..8 {
            assert_eq!(s.get_pixel_color(i), ColorVal::RED);
        }
        // pattern [1,2]: one on, two off, repeating; offset shifts the phase
        let mut s = strip(6);
        led_on(&mut s, ColorVal::GREEN, &pattern(&[1, 2]), 0);
        let expected = [ColorVal::GREEN, 0, 0, ColorVal::GREEN, 0, 0];
        for i in 0..6 {
            assert_eq!(s.get_pixel_color(i), expected[i]);
        }
        let mut s = strip(6);
        led_on(&mut s, ColorVal::GREEN, &pattern(&[1, 2]), 1);
        // (i+1)%3 < 1 -> i = 2, 5
        let expected = [0, 0, ColorVal::GREEN, 0, 0, ColorVal::GREEN];
        for i in 0..6 {
            assert_eq!(s.get_pixel_color(i), expected[i]);
        }
        led_off(&mut s);
        for i in 0..6 {
            assert_eq!(s.get_pixel_color(i), 0);
        }
    }

    #[test]
    fn show_color_and_clear_effects() {
        let mut s = strip(4);
        show_color(&mut s, &json!({"color": ColorVal::BLUE, "pattern": [2, 2]}), &Terminator::default());
        // (i+0)%4 < 2: pixels 0,1 lit; 2,3 off
        assert_eq!(s.get_pixel_color(0), ColorVal::BLUE);
        assert_eq!(s.get_pixel_color(1), ColorVal::BLUE);
        assert_eq!(s.get_pixel_color(2), 0);
        assert_eq!(s.get_pixel_color(3), 0);
        // no color arg defaults to white, solid
        show_color(&mut s, &json!({}), &Terminator::default());
        assert_eq!(s.get_pixel_color(3), ColorVal::WHITE);
        clear(&mut s, &json!({}), &Terminator::default());
        assert_eq!(s.get_pixel_color(3), 0);
    }

    #[test]
    fn color_wipe_fills_strip_then_stops() {
        let mut s = strip(5);
        // speedDelay scaled per pixel; terminator never trips
        color_wipe(&mut s, &json!({"color": ColorVal::ORANGE, "speedDelay": 0}), &Terminator::default());
        for i in 0..5 {
            assert_eq!(s.get_pixel_color(i), ColorVal::ORANGE);
        }
    }

    #[test]
    fn terminated_effect_stops_early() {
        let mut s = strip(100);
        let term = Terminator::default();
        term.set_terminate();
        // a rainbow cycle with a pre-terminated flag exits immediately
        rainbow_cycle(&mut s, &json!({"wait_ms": 0}), &term);
        // chase with termination also returns promptly without panicking
        chase(&mut s, &json!({"speedDelay": 0, "iterations": 1000}), &term);
    }

    #[test]
    fn chase_pattern_offsets_advance() {
        let mut s = strip(6);
        chase(
            &mut s,
            &json!({"color": ColorVal::RED, "pattern": [1, 2], "speedDelay": 0, "iterations": 1}),
            &Terminator::default(),
        );
        // after the final iteration (offset 2) the pattern phase is offset by 2:
        // (i+2)%3 < 1 -> pixels 1 and 4 are lit
        assert_eq!(s.get_pixel_color(1), ColorVal::RED);
        assert_eq!(s.get_pixel_color(4), ColorVal::RED);
        assert_eq!(s.get_pixel_color(0), 0);
    }

    #[test]
    fn empty_strip_effects_are_noops() {
        let mut s = strip(0);
        let t = Terminator::default();
        rainbow(&mut s, &json!({}), &t);
        rainbow_cycle(&mut s, &json!({}), &t);
        color_wipe(&mut s, &json!({}), &t);
        sparkle(&mut s, &json!({}), &t);
        meteor(&mut s, &json!({}), &t);
        larson_scanner(&mut s, &json!({}), &t);
    }

    #[test]
    fn manager_registers_defaults_and_resolves() {
        let mgr = LedManager::new(&json!({"LED": {"LED_COUNT": 8, "LED_ROWS": 1}}));
        // defaults are applied at server startup (init_LED_effects)
        mgr.apply_assignments(None);
        // Python default assignments (init_LED_effects)
        assert_eq!(mgr.get_event_effect("raceStage").as_deref(), Some("stripColor2_1"));
        assert_eq!(mgr.get_event_effect("raceStart").as_deref(), Some("stripColorSolid"));
        assert_eq!(mgr.get_event_effect("raceFinish").as_deref(), Some("stripColor4_4"));
        assert_eq!(mgr.get_event_effect("raceStop").as_deref(), Some("stripColorSolid"));
        assert_eq!(mgr.get_event_effect("lapsClear").as_deref(), Some("clear"));
        assert_eq!(mgr.get_event_effect("crossingEnter").as_deref(), Some("stripSparkle"));
        assert_eq!(mgr.get_event_effect("crossingExit").as_deref(), Some("none"));
        assert_eq!(mgr.get_event_effect("startup").as_deref(), Some("rainbowCycle"));
        assert_eq!(mgr.get_event_effect("manualColor").as_deref(), Some("stripColor"));
        // unknown event has no binding
        assert!(mgr.get_event_effect("noSuchEvent").is_none());
    }

    #[test]
    fn manager_saved_assignments_override_defaults() {
        let mgr = LedManager::new(&json!({"LED": {"LED_COUNT": 4}}));
        mgr.apply_assignments(Some(&json!({"raceStart": "stripBlink"})));
        assert_eq!(mgr.get_event_effect("raceStart").as_deref(), Some("stripBlink"));
        // defaults still hold for unassigned events
        assert_eq!(mgr.get_event_effect("raceStop").as_deref(), Some("stripColorSolid"));
        // unknown effect names are rejected
        assert!(!mgr.set_event_effect("raceStart", "notAnEffect"));
        assert!(mgr.set_event_effect("raceStart", "stripWipe"));
        assert_eq!(mgr.get_event_effect("raceStart").as_deref(), Some("stripWipe"));
    }

    #[test]
    fn manager_trigger_runs_effect_and_stops_previous() {
        let mgr = LedManager::new(&json!({"LED": {"LED_COUNT": 8}}));
        mgr.apply_assignments(None);
        // rainbowCycle runs until terminated; triggering another effect must
        // stop it rather than run two at once
        mgr.trigger("startup", &json!({}));
        std::thread::sleep(std::time::Duration::from_millis(50));
        mgr.trigger("raceStart", &json!({}));
        std::thread::sleep(std::time::Duration::from_millis(50));
        // no panic and the strip reflects the later effect (solid white)
        let s = mgr.strip.lock().unwrap();
        assert_eq!(s.get_pixel_color(0), ColorVal::WHITE);
    }

    #[test]
    fn strip_creation_sizes() {
        // rows < 1 -> single row of count pixels
        let s = Strip::new(8, 0);
        assert_eq!(s.num_pixels(), 8);
        // rows split the count
        let s = Strip::new(16, 2);
        assert_eq!(s.num_pixels(), 16);
    }

    #[test]
    fn color_order_remap() {
        let c = color(1, 2, 3);
        assert_eq!(reorder(c, "GRB"), [2, 1, 3]);
        assert_eq!(reorder(c, "RGB"), [1, 2, 3]);
        assert_eq!(reorder(c, "BGR"), [3, 2, 1]);
        assert_eq!(reorder(c, "GBR"), [2, 3, 1]);
        // unknown falls back to RGB
        assert_eq!(reorder(c, "junk"), [1, 2, 3]);
    }

    #[test]
    fn ws2812_spi_encoding_matches_bit_pattern() {
        // one GRB pixel: G=0b10101010 R=0b00001111 B=0b11110000, full brightness
        let bytes = ws2812_spi_bytes(&[color(0x0F, 0xAA, 0xF0)], 255, "GRB");
        // 24 data bits -> 9 SPI bytes (72 bits), then 32 zero latch bytes
        assert_eq!(bytes.len(), 9 + 32);
        assert!(bytes[9..].iter().all(|&b| b == 0));
        // reconstruct the bit stream: '1' -> 110, '0' -> 100
        let mut bits = Vec::new();
        for &b in &bytes[..9] {
            for i in (0..8).rev() {
                let pair = (b >> i) & 1;
                bits.push(pair == 1); // first bit of the 3-bit group
            }
        }
        // bits.len() is 72 but only 24 groups matter: reassemble as triplets
        let mut groups = Vec::new();
        for chunk in bits.chunks(3) {
            groups.push((chunk[0], chunk[2]));
        }
        // GRB order: G=0xAA -> 10101010, R=0x0F, B=0xF0
        let expected_bits = {
            let mut v = Vec::new();
            for channel in [0xAAu8, 0x0F, 0xF0] {
                for i in (0..8).rev() {
                    let on = (channel >> i) & 1 == 1;
                    v.push((on, !on));
                }
            }
            v
        };
        assert_eq!(groups, expected_bits);
        // brightness scaling: half brightness zeroes the low bit patterns' scale
        let dimmed = ws2812_spi_bytes(&[ColorVal::WHITE], 128, "GRB");
        assert_ne!(dimmed[..9], ws2812_spi_bytes(&[ColorVal::WHITE], 255, "GRB")[..9]);
    }

    #[test]
    fn backend_selection_prefers_ansi_without_hardware() {
        // no LED_COUNT and no serial controller -> plain ANSI strip
        let s = Strip::new_from_config(&json!({"LED": {"LED_COUNT": 0}}), 32);
        assert!(matches!(s.backend, StripBackend::Ansi { .. }));
        // LED_COUNT without any spidev in the test env -> ANSI emulation
        let s = Strip::new_from_config(&json!({"LED": {"LED_COUNT": 8}}), 32);
        assert!(matches!(s.backend, StripBackend::Ansi { .. }));
    }

    // ---- character handler (rh_led_handler_character) ----

    fn led_panel_cfg(count: u64, rows: u64, rotate: i64, inverted: bool) -> Value {
        json!({
            "LED": {
                "LED_COUNT": count,
                "LED_ROWS": rows,
                "PANEL_ROTATE": rotate,
                "INVERTED_PANEL_ROWS": inverted,
            }
        })
    }

    fn strip_nonzero(s: &Strip) -> Vec<(usize, u32)> {
        (0..s.num_pixels())
            .filter_map(|i| {
                let v = s.get_pixel_color(i);
                if v != 0 {
                    Some((i, v))
                } else {
                    None
                }
            })
            .collect()
    }

    fn assert_same_pixels(actual: &[(usize, u32)], expected: &[(usize, u32)]) {
        assert_eq!(
            actual.len(),
            expected.len(),
            "lit pixel count differs\nactual: {:?}\nexpected: {:?}",
            actual,
            expected
        );
        for (a, e) in actual.iter().zip(expected.iter()) {
            assert_eq!(a, e, "pixel list differs");
        }
    }

    fn render_text(config: &Value, text: &str, color: u32) -> Vec<(usize, u32)> {
        let count = panel_cfg_int(config, "LED_COUNT", 0) as usize;
        let mut s = Strip::new(count, 1);
        print_character(
            &mut s,
            &json!({"text": text, "color": color}),
            &Terminator::default(),
            config,
        );
        strip_nonzero(&s)
    }

    fn grid_snapshot(status: i64, results: Value, colors: &[u32]) -> LedSnapshot {
        LedSnapshot {
            race_status: status,
            results: Some(results),
            seat_colors: colors.to_vec(),
            pilot_colors: HashMap::new(),
            led_color_mode: 0,
        }
    }

    fn grid_leaderboard() -> Value {
        json!({
            "by_race_time": [
                {"node": 2, "laps": 1, "callsign": "AAA", "position": 4},
                {"node": 0, "laps": 0, "callsign": "Bob", "position": 3},
                {"node": 5, "laps": 25, "callsign": "Ccc", "position": 1},
                {"node": 1, "laps": 12, "callsign": "Ddd", "position": 2},
            ],
            "meta": {"primary_leaderboard": "by_race_time"}
        })
    }

    fn render_grid(config: &Value, snap: &LedSnapshot) -> Vec<(usize, u32)> {
        let count = panel_cfg_int(config, "LED_COUNT", 0) as usize;
        let mut s = Strip::new(count, 1);
        let ctx = CharContext {
            config,
            snapshot: Some(snap),
        };
        multi_lap_grid(&mut s, &json!({}), &Terminator::default(), &ctx);
        strip_nonzero(&s)
    }

    #[test]
    fn convert_color_splits_rgb() {
        assert_eq!(convert_color(0x123456), (0x12, 0x34, 0x56));
        assert_eq!(convert_color(ColorVal::WHITE), (255, 255, 255));
        assert_eq!(convert_color(0x00ff00), (0, 255, 0));
        assert_eq!(convert_color(0), (0, 0, 0));
    }

    #[test]
    fn panel_img_sizes_and_rotation_axis_swap() {
        let p = get_panel_img(&led_panel_cfg(512, 16, 0, false));
        assert_eq!((p.width, p.height), (32, 16));
        let p = get_panel_img(&led_panel_cfg(512, 16, 1, false));
        assert_eq!((p.width, p.height), (16, 32));
        let p = get_panel_img(&led_panel_cfg(256, 16, 0, false));
        assert_eq!((p.width, p.height), (16, 16));
        // Config.get(..., as_int=True) also accepts numeric/boolean strings
        let cfg = json!({
            "LED": {"LED_COUNT": "512", "LED_ROWS": "16", "PANEL_ROTATE": "1", "INVERTED_PANEL_ROWS": "true"}
        });
        let p = get_panel_img(&cfg);
        assert_eq!((p.width, p.height), (16, 32));
    }

    #[test]
    fn panel_rotate_matches_pillow() {
        // 3x2 image with values 1..6; PIL rotate(90, expand=True) gives
        // [3 6; 2 5; 1 4]
        let mut p = Panel::new(3, 2);
        for (i, px) in p.pixels.iter_mut().enumerate() {
            *px = [i as u8 + 1, 0, 0];
        }
        let vals = |r: &Panel| r.pixels.iter().map(|px| px[0]).collect::<Vec<u8>>();
        assert_eq!(vals(&p.rotate(90)), vec![3, 6, 2, 5, 1, 4]);
        assert_eq!(vals(&p.rotate(180)), vec![6, 5, 4, 3, 2, 1]);
        assert_eq!(vals(&p.rotate(270)), vec![4, 1, 5, 2, 6, 3]);
        assert_eq!(vals(&p.rotate(-90)), vec![4, 1, 5, 2, 6, 3]);
        assert_eq!(vals(&p.rotate(0)), vec![1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn set_pixels_maps_rows_and_inverted_rows() {
        let mut img = Panel::new(4, 2);
        for y in 0..2 {
            for x in 0..4 {
                img.pixels[y * 4 + x] = [x as u8, y as u8, 0];
            }
        }
        let cfg = led_panel_cfg(8, 2, 0, false);
        let mut s = Strip::new(8, 1);
        set_pixels(&mut s, &img, 4, &cfg);
        for i in 0..8 {
            assert_eq!(s.get_pixel_color(i), color((i % 4) as u32, (i / 4) as u32, 0));
        }
        // INVERTED_PANEL_ROWS reverses the even (0th) row only
        let cfg = led_panel_cfg(8, 2, 0, true);
        let mut s = Strip::new(8, 1);
        set_pixels(&mut s, &img, 4, &cfg);
        for col in 0..4 {
            assert_eq!(s.get_pixel_color(col), color((3 - col) as u32, 0, 0));
            assert_eq!(s.get_pixel_color(4 + col), color(col as u32, 1, 0));
        }
    }

    #[test]
    fn print_character_matches_pillow() {
        let cfg = led_panel_cfg(256, 16, 0, false);
        assert_same_pixels(
            &render_text(&cfg, "1", ColorVal::WHITE),
            EXPECTED_PRINT_16X16_1_WHITE,
        );
        assert_same_pixels(
            &render_text(&cfg, "12:34.5", 0x00ff00),
            EXPECTED_PRINT_16X16_12345_GREEN,
        );
        // 8-row panel -> 8px font
        let cfg8 = led_panel_cfg(128, 8, 0, false);
        assert_same_pixels(
            &render_text(&cfg8, "12", ColorVal::WHITE),
            EXPECTED_PRINT_16X8_12_WHITE,
        );
        // PANEL_ROTATE = 90 and inverted rows on a 32x16 panel
        let cfg_rot = led_panel_cfg(512, 16, 1, false);
        assert_same_pixels(
            &render_text(&cfg_rot, "1", ColorVal::WHITE),
            EXPECTED_PRINT_32X16_ROT90_1_WHITE,
        );
        let cfg_inv = led_panel_cfg(512, 16, 0, true);
        assert_same_pixels(
            &render_text(&cfg_inv, "1", ColorVal::WHITE),
            EXPECTED_PRINT_32X16_INV_1_WHITE,
        );
    }

    #[test]
    fn print_character_without_text_or_strip_is_noop() {
        let cfg = led_panel_cfg(256, 16, 0, false);
        let mut s = Strip::new(256, 1);
        let term = Terminator::default();
        print_character(&mut s, &json!({}), &term, &cfg);
        assert_eq!(strip_nonzero(&s).len(), 0);
        // no strip pixels at all: set_pixels returns early, no panic
        let mut empty = Strip::new(0, 1);
        print_character(&mut empty, &json!({"text": "1"}), &term, &cfg);
        assert_eq!(empty.num_pixels(), 0);
        // colour 0 (falsy) falls back to white like Python's `and args['color']`
        let pixels = render_text(&cfg, "1", 0);
        assert_eq!(pixels, EXPECTED_PRINT_16X16_1_WHITE);
    }

    #[test]
    fn data_handler_displays_lap_number_time_position_heat_and_message() {
        let cfg = led_panel_cfg(256, 16, 0, false);
        let term = Terminator::default();
        let ctx = CharContext {
            config: &cfg,
            snapshot: None,
        };
        let mut s = Strip::new(256, 1);

        // first crossing (lap_number 0) renders nothing
        data_handler(
            &mut s,
            &json!({"data": "lap_number", "lap": {"lap_number": 0}}),
            &term,
            &ctx,
        );
        assert_eq!(strip_nonzero(&s).len(), 0);

        // lap_number 4 -> "4"
        data_handler(
            &mut s,
            &json!({"data": "lap_number", "lap": {"lap_number": 4}}),
            &term,
            &ctx,
        );
        assert_same_pixels(
            &strip_nonzero(&s),
            &render_text(&cfg, "4", ColorVal::WHITE),
        );

        // lap_time 12345 ms -> "12.3"
        let mut s = Strip::new(256, 1);
        data_handler(
            &mut s,
            &json!({"data": "lap_time", "lap": {"lap_time": 12345.0}}),
            &term,
            &ctx,
        );
        assert_same_pixels(
            &strip_nonzero(&s),
            &render_text(&cfg, "12.3", ColorVal::WHITE),
        );

        // position from the results leaderboard
        let mut s = Strip::new(256, 1);
        data_handler(
            &mut s,
            &json!({
                "data": "position",
                "node_index": 5,
                "results": {
                    "by_race_time": [{"node": 5, "position": 1}],
                    "meta": {"primary_leaderboard": "by_race_time"}
                }
            }),
            &term,
            &ctx,
        );
        assert_same_pixels(
            &strip_nonzero(&s),
            &render_text(&cfg, "1", ColorVal::WHITE),
        );

        // heat id, message and staging (hidden -> "X")
        let mut s = Strip::new(256, 1);
        data_handler(&mut s, &json!({"data": "heat_id", "heat_id": 7}), &term, &ctx);
        assert_same_pixels(
            &strip_nonzero(&s),
            &render_text(&cfg, "7", ColorVal::WHITE),
        );

        let mut s = Strip::new(256, 1);
        data_handler(
            &mut s,
            &json!({"data": "message", "message": "Hi"}),
            &term,
            &ctx,
        );
        assert_same_pixels(
            &strip_nonzero(&s),
            &render_text(&cfg, "Hi", ColorVal::WHITE),
        );

        let mut s = Strip::new(256, 1);
        data_handler(
            &mut s,
            &json!({"data": "staging", "hide_stage_timer": true, "pi_starts_at_s": 0.0}),
            &term,
            &ctx,
        );
        assert_same_pixels(
            &strip_nonzero(&s),
            &render_text(&cfg, "X", ColorVal::WHITE),
        );

        // no data / unknown data: nothing drawn, no panic
        let mut s = Strip::new(256, 1);
        data_handler(&mut s, &json!({}), &term, &ctx);
        data_handler(&mut s, &json!({"data": "nope"}), &term, &ctx);
        assert_eq!(strip_nonzero(&s).len(), 0);
    }

    #[test]
    fn data_handler_lap_time_rounds_like_python_format() {
        let cfg = led_panel_cfg(256, 16, 0, false);
        let term = Terminator::default();
        let ctx = CharContext {
            config: &cfg,
            snapshot: None,
        };
        for (ms, text) in [(900.0, "0.9"), (1000.0, "1.0"), (999.0, "1.0")] {
            let mut s = Strip::new(256, 1);
            data_handler(
                &mut s,
                &json!({"data": "lap_time", "lap": {"lap_time": ms}}),
                &term,
                &ctx,
            );
            assert_same_pixels(
                &strip_nonzero(&s),
                &render_text(&cfg, text, ColorVal::WHITE),
            );
        }
    }

    #[test]
    fn scroll_text_frames_match_pillow() {
        let cfg = led_panel_cfg(128, 8, 0, false);
        let term = Terminator::default();
        let ctx = CharContext {
            config: &cfg,
            snapshot: None,
        };
        let font = panel_font(8).expect("panel font");
        let fill = convert_color(ColorVal::WHITE);
        let mut panel = get_panel_img(&cfg);
        assert_eq!((panel.width, panel.height), (16, 8));
        let draw_y = (panel.height as i32 - 8) / 2;
        let mut s = Strip::new(128, 1);
        // The recorded frames are taken after drawing i = -16, -15, -14.
        for (i, expected) in [
            (-16, &EXPECTED_SCROLL_16X8_1_FRAME0[..]),
            (-15, &EXPECTED_SCROLL_16X8_1_FRAME1[..]),
            (-14, &EXPECTED_SCROLL_16X8_1_FRAME2[..]),
        ] {
            scroll_frame(
                &mut s,
                &mut panel,
                i,
                "1",
                font,
                8.0,
                draw_y,
                fill,
                &cfg,
            );
            assert_same_pixels(&strip_nonzero(&s), expected);
        }
        // scrollText needs data=message or data=lap_time
        let mut s = Strip::new(128, 1);
        scroll_text(&mut s, &json!({"data": "nope"}), &term, &ctx);
        assert_eq!(strip_nonzero(&s).len(), 0);
        // a pre-terminated scroll draws only its first frame (all black) and returns
        let mut s = Strip::new(128, 1);
        let done = Terminator::default();
        done.set_terminate();
        scroll_text(
            &mut s,
            &json!({"data": "message", "message": "1"}),
            &done,
            &ctx,
        );
        assert_eq!(strip_nonzero(&s).len(), 0);
    }

    #[test]
    fn scroll_text_lap_time_uses_lap_time_formatted() {
        let cfg = led_panel_cfg(256, 16, 0, false);
        let done = Terminator::default();
        done.set_terminate();
        let ctx = CharContext {
            config: &cfg,
            snapshot: None,
        };
        let mut s = Strip::new(256, 1);
        // pre-terminated: returns after the first (blank, x=16) frame, no panic
        scroll_text(
            &mut s,
            &json!({
                "data": "lap_time",
                "lap": {"lap_time_formatted": "0:12.345"},
                "color": 0xff0000
            }),
            &done,
            &ctx,
        );
        assert_eq!(strip_nonzero(&s).len(), 0);
    }

    #[test]
    fn multi_lap_grid_matches_pillow() {
        let seat_colors = vec![0x0022ff, 0xff5500, 0x00ff22, 0x000000, 0x000000, 0xff0055];
        let lb = grid_leaderboard();

        let cfg = led_panel_cfg(512, 16, 0, false);
        let snap = grid_snapshot(1, lb.clone(), &seat_colors); // RACING
        assert_same_pixels(&render_grid(&cfg, &snap), EXPECTED_GRID_32X16_RACING);

        let snap = grid_snapshot(2, lb.clone(), &seat_colors); // DONE
        assert_same_pixels(&render_grid(&cfg, &snap), EXPECTED_GRID_32X16_DONE);

        let cfg32 = led_panel_cfg(1024, 32, 0, false);
        let snap = grid_snapshot(1, lb.clone(), &seat_colors);
        assert_same_pixels(&render_grid(&cfg32, &snap), EXPECTED_GRID_32X32_RACING);

        // height < 16: multiLapGrid returns without drawing
        let cfg8 = led_panel_cfg(128, 8, 0, false);
        let snap = grid_snapshot(1, lb, &seat_colors);
        assert_eq!(render_grid(&cfg8, &snap).len(), 0);

        // missing results / snapshot: no-op
        let mut s = Strip::new(512, 1);
        let ctx = CharContext {
            config: &cfg,
            snapshot: None,
        };
        multi_lap_grid(&mut s, &json!({}), &Terminator::default(), &ctx);
        assert_eq!(strip_nonzero(&s).len(), 0);
    }

    #[test]
    fn snapshot_display_color_uses_leaderboard_in_pilot_mode() {
        let mut snap = grid_snapshot(1, grid_leaderboard(), &[0x111111, 0x222222]);
        snap.pilot_colors.insert(42, 0xabcdef);
        snap.led_color_mode = 1;
        // node 5 is piloted by pilot_id absent -> falls back to seat colour
        assert_eq!(snap.get_display_color(5, true), 0xffffff);
        // give the row a pilot id with a known colour
        snap.results = Some(json!({
            "by_race_time": [{"node": 1, "pilot_id": 42}],
            "meta": {"primary_leaderboard": "by_race_time"}
        }));
        assert_eq!(snap.get_display_color(1, true), 0xabcdef);
        // from_result=false always uses the seat colour
        assert_eq!(snap.get_display_color(1, false), 0x222222);
        assert_eq!(snap.get_display_color(0, false), 0x111111);
        // out-of-range seats fall back to white (RHRace.get_seat_color)
        assert_eq!(snap.get_display_color(99, true), 0xffffff);
    }

    #[test]
    fn manager_registers_character_effects_by_panel_config() {
        let panel = LedManager::new(&json!({"LED": {"LED_COUNT": 512, "LED_ROWS": 16}}));
        let names = panel.effect_names();
        for name in [
            "textLapNumber",
            "textLapTime",
            "textPosition",
            "scrollLapTime",
            "textMessage",
            "textRaceWin",
            "textStaging",
            "textLapGrid",
        ] {
            assert!(names.iter().any(|n| n == name), "missing effect {}", name);
        }
        // LED_ROWS < 16: no 4-seat grid (discover()'s panel gate)
        let small = LedManager::new(&json!({"LED": {"LED_COUNT": 128, "LED_ROWS": 8}}));
        assert!(!small.effect_names().iter().any(|n| n == "textLapGrid"));
        // manual list excludes manual:false effects; grid is manual
        let manual: Vec<String> = panel
            .manual_effect_list()
            .iter()
            .filter_map(|e| e["name"].as_str().map(|s| s.to_string()))
            .collect();
        assert!(manual.contains(&"textLapGrid".to_string()));
        assert!(!manual.contains(&"textLapNumber".to_string()));
        assert!(!manual.contains(&"stripStaging".to_string()));
        assert!(manual.contains(&"stripColorSolid".to_string()));
        // labels come straight from the plugin
        let item = panel
            .manual_effect_list()
            .into_iter()
            .find(|e| e["name"] == "textLapGrid")
            .expect("grid in manual list");
        assert_eq!(item["label"], "Text: 4-Seat Lap Count");
    }

    #[test]
    fn manager_effect_setup_offers_character_effects_per_event() {
        let mgr = LedManager::new(&json!({"LED": {"LED_COUNT": 512, "LED_ROWS": 16}}));
        mgr.apply_assignments(None);
        let setup = mgr.effect_setup_payload();
        let events = setup["events"].as_array().expect("events array");
        let event = |name: &str| {
            events
                .iter()
                .find(|e| e["event"] == name)
                .unwrap_or_else(|| panic!("event {} missing", name))
                .clone()
        };
        let find = |ev: &Value, effect: &str| -> Option<String> {
            ev["effects"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["name"] == effect)
                .and_then(|e| e["label"].as_str())
                .map(|s| s.to_string())
        };
        // raceStage recommends Text: Countdown with the "* " prefix
        let stage = event("raceStage");
        assert_eq!(stage["label"], "Race Staging");
        assert_eq!(
            find(&stage, "textStaging").as_deref(),
            Some("* Text: Countdown")
        );
        // default assignment selected
        assert_eq!(stage["selected"], "stripColor2_1");
        // raceLapRecorded recommends the lap text/scroll effects
        let lap = event("raceLapRecorded");
        assert_eq!(
            find(&lap, "textLapNumber").as_deref(),
            Some("* Text: Lap Count")
        );
        assert_eq!(
            find(&lap, "textLapTime").as_deref(),
            Some("* Text: Lap Time")
        );
        assert_eq!(
            find(&lap, "scrollLapTime").as_deref(),
            Some("* Text Scroll: Lap Time")
        );
        // textMessage is recommended for messages and startup
        let msg = event("messageStandard");
        assert_eq!(
            find(&msg, "textMessage").as_deref(),
            Some("* Text Scroll: Message")
        );
        let startup = event("startup");
        assert_eq!(
            find(&startup, "textMessage").as_deref(),
            Some("* Text Scroll: Message")
        );
        // textLapGrid is wired to the idle events
        let idle = event(IDLE_RACING);
        assert!(find(&idle, "textLapGrid").is_some());
        // selecting an effect updates `selected`
        assert!(mgr.set_event_effect("raceLapRecorded", "textLapTime"));
        let lap = mgr
            .effect_setup_payload()["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["event"] == "raceLapRecorded")
            .cloned()
            .unwrap();
        assert_eq!(lap["selected"], "textLapTime");
        // unknown effects are rejected
        assert!(!mgr.set_event_effect("raceLapRecorded", "nope"));
    }

    #[test]
    fn manager_trigger_runs_character_effect() {
        let mgr = LedManager::new(&json!({"LED": {"LED_COUNT": 256, "LED_ROWS": 16}}));
        mgr.apply_assignments(None);
        assert!(mgr.set_event_effect("LED_MANUAL", "textLapNumber"));
        mgr.trigger("LED_MANUAL", &json!({"lap": {"lap_number": 3}}));
        let mut lit = false;
        for _ in 0..200 {
            let s = mgr.strip.lock().unwrap();
            if (0..s.num_pixels()).any(|i| s.get_pixel_color(i) != 0) {
                lit = true;
                break;
            }
            drop(s);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(lit, "character effect did not draw on the strip");
    }

const EXPECTED_PRINT_16X16_1_WHITE: &[(usize, u32)] = &[
    (39, 0xffffff), (40, 0xffffff), (54, 0xffffff), (55, 0xffffff), (56, 0xffffff), (69, 0xffffff),
    (70, 0xffffff), (71, 0xffffff), (72, 0xffffff), (87, 0xffffff), (88, 0xffffff),
    (103, 0xffffff), (104, 0xffffff), (119, 0xffffff), (120, 0xffffff), (135, 0xffffff),
    (136, 0xffffff), (151, 0xffffff), (152, 0xffffff), (167, 0xffffff), (168, 0xffffff),
    (183, 0xffffff), (184, 0xffffff), (199, 0xffffff), (200, 0xffffff), (215, 0xffffff),
    (216, 0xffffff),
];

const EXPECTED_PRINT_16X8_12_WHITE: &[(usize, u32)] = &[
    (20, 0xffffff), (21, 0xffffff), (24, 0xffffff), (25, 0xffffff), (37, 0xffffff), (39, 0xffffff),
    (42, 0xffffff), (53, 0xffffff), (58, 0xffffff), (69, 0xffffff), (72, 0xffffff), (73, 0xffffff),
    (85, 0xffffff), (87, 0xffffff), (101, 0xffffff), (103, 0xffffff), (104, 0xffffff),
    (105, 0xffffff), (106, 0xffffff),
];

const EXPECTED_PRINT_16X16_12345_GREEN: &[(usize, u32)] = &[
    (80, 0x00ff00), (86, 0x00ff00), (87, 0x00ff00), (92, 0x00ff00), (97, 0x00ff00),
    (101, 0x00ff00), (104, 0x00ff00), (107, 0x00ff00), (113, 0x00ff00), (115, 0x00ff00),
    (119, 0x00ff00), (122, 0x00ff00), (125, 0x00ff00), (128, 0x00ff00), (136, 0x00ff00),
    (138, 0x00ff00), (141, 0x00ff00), (149, 0x00ff00), (152, 0x00ff00), (154, 0x00ff00),
    (155, 0x00ff00), (156, 0x00ff00), (157, 0x00ff00), (160, 0x00ff00), (161, 0x00ff00),
    (163, 0x00ff00), (166, 0x00ff00), (167, 0x00ff00), (173, 0x00ff00), (175, 0x00ff00),
];

const EXPECTED_PRINT_32X16_ROT90_1_WHITE: &[(usize, u32)] = &[
    (234, 0xffffff), (235, 0xffffff), (236, 0xffffff), (237, 0xffffff), (238, 0xffffff),
    (239, 0xffffff), (240, 0xffffff), (241, 0xffffff), (242, 0xffffff), (243, 0xffffff),
    (244, 0xffffff), (245, 0xffffff), (266, 0xffffff), (267, 0xffffff), (268, 0xffffff),
    (269, 0xffffff), (270, 0xffffff), (271, 0xffffff), (272, 0xffffff), (273, 0xffffff),
    (274, 0xffffff), (275, 0xffffff), (276, 0xffffff), (277, 0xffffff), (299, 0xffffff),
    (300, 0xffffff), (332, 0xffffff),
];

const EXPECTED_PRINT_32X16_INV_1_WHITE: &[(usize, u32)] = &[
    (79, 0xffffff), (80, 0xffffff), (110, 0xffffff), (111, 0xffffff), (112, 0xffffff),
    (143, 0xffffff), (144, 0xffffff), (145, 0xffffff), (146, 0xffffff), (175, 0xffffff),
    (176, 0xffffff), (207, 0xffffff), (208, 0xffffff), (239, 0xffffff), (240, 0xffffff),
    (271, 0xffffff), (272, 0xffffff), (303, 0xffffff), (304, 0xffffff), (335, 0xffffff),
    (336, 0xffffff), (367, 0xffffff), (368, 0xffffff), (399, 0xffffff), (400, 0xffffff),
    (431, 0xffffff), (432, 0xffffff),
];

const EXPECTED_GRID_32X16_RACING: &[(usize, u32)] = &[
    (38, 0x0022ff), (39, 0x0022ff), (40, 0x0022ff), (53, 0xff5500), (54, 0xff5500), (57, 0xff5500),
    (58, 0xff5500), (70, 0x0022ff), (73, 0x0022ff), (86, 0xff5500), (88, 0xff5500), (91, 0xff5500),
    (102, 0x0022ff), (103, 0x0022ff), (104, 0x0022ff), (118, 0xff5500), (123, 0xff5500),
    (134, 0x0022ff), (137, 0x0022ff), (150, 0xff5500), (153, 0xff5500), (154, 0xff5500),
    (166, 0x0022ff), (169, 0x0022ff), (182, 0xff5500), (184, 0xff5500), (198, 0x0022ff),
    (199, 0x0022ff), (200, 0x0022ff), (214, 0xff5500), (216, 0xff5500), (217, 0xff5500),
    (218, 0xff5500), (219, 0xff5500), (295, 0x00ff22), (296, 0x00ff22), (328, 0x00ff22),
    (344, 0xff0055), (360, 0x00ff22), (376, 0xff0055), (392, 0x00ff22), (406, 0xff0055),
    (407, 0xff0055), (408, 0xff0055), (409, 0xff0055), (410, 0xff0055), (424, 0x00ff22),
    (440, 0xff0055), (456, 0x00ff22), (472, 0xff0055),
];

const EXPECTED_GRID_32X16_DONE: &[(usize, u32)] = &[
    (39, 0x0022ff), (40, 0x0022ff), (53, 0xff5500), (54, 0xff5500), (57, 0xff5500), (58, 0xff5500),
    (70, 0x0022ff), (73, 0x0022ff), (86, 0xff5500), (88, 0xff5500), (91, 0xff5500),
    (102, 0x0022ff), (104, 0x0022ff), (105, 0x0022ff), (118, 0xff5500), (123, 0xff5500),
    (134, 0x0022ff), (135, 0x0022ff), (137, 0x0022ff), (150, 0xff5500), (153, 0xff5500),
    (154, 0xff5500), (166, 0x0022ff), (169, 0x0022ff), (182, 0xff5500), (184, 0xff5500),
    (199, 0x0022ff), (200, 0x0022ff), (214, 0xff5500), (216, 0xff5500), (217, 0xff5500),
    (218, 0xff5500), (219, 0xff5500), (295, 0x00ff22), (296, 0x00ff22), (328, 0x00ff22),
    (344, 0xff0055), (360, 0x00ff22), (376, 0xff0055), (392, 0x00ff22), (406, 0xff0055),
    (407, 0xff0055), (408, 0xff0055), (409, 0xff0055), (410, 0xff0055), (424, 0x00ff22),
    (440, 0xff0055), (456, 0x00ff22), (472, 0xff0055),
];

const EXPECTED_GRID_32X32_RACING: &[(usize, u32)] = &[
    (68, 0x0022ff), (69, 0x0022ff), (70, 0x0022ff), (71, 0x0022ff), (72, 0x0022ff), (73, 0x0022ff),
    (74, 0x0022ff), (84, 0xff5500), (85, 0xff5500), (88, 0xff5500), (89, 0xff5500), (90, 0xff5500),
    (91, 0xff5500), (92, 0xff5500), (100, 0x0022ff), (101, 0x0022ff), (102, 0x0022ff),
    (103, 0x0022ff), (104, 0x0022ff), (105, 0x0022ff), (106, 0x0022ff), (107, 0x0022ff),
    (115, 0xff5500), (116, 0xff5500), (117, 0xff5500), (119, 0xff5500), (120, 0xff5500),
    (121, 0xff5500), (122, 0xff5500), (123, 0xff5500), (124, 0xff5500), (125, 0xff5500),
    (132, 0x0022ff), (133, 0x0022ff), (138, 0x0022ff), (139, 0x0022ff), (140, 0x0022ff),
    (146, 0xff5500), (147, 0xff5500), (148, 0xff5500), (149, 0xff5500), (151, 0xff5500),
    (152, 0xff5500), (156, 0xff5500), (157, 0xff5500), (164, 0x0022ff), (165, 0x0022ff),
    (171, 0x0022ff), (172, 0x0022ff), (180, 0xff5500), (181, 0xff5500), (183, 0xff5500),
    (184, 0xff5500), (188, 0xff5500), (189, 0xff5500), (196, 0x0022ff), (197, 0x0022ff),
    (202, 0x0022ff), (203, 0x0022ff), (212, 0xff5500), (213, 0xff5500), (220, 0xff5500),
    (221, 0xff5500), (228, 0x0022ff), (229, 0x0022ff), (230, 0x0022ff), (231, 0x0022ff),
    (232, 0x0022ff), (233, 0x0022ff), (234, 0x0022ff), (244, 0xff5500), (245, 0xff5500),
    (251, 0xff5500), (252, 0xff5500), (260, 0x0022ff), (261, 0x0022ff), (262, 0x0022ff),
    (263, 0x0022ff), (264, 0x0022ff), (265, 0x0022ff), (266, 0x0022ff), (267, 0x0022ff),
    (276, 0xff5500), (277, 0xff5500), (282, 0xff5500), (283, 0xff5500), (284, 0xff5500),
    (292, 0x0022ff), (293, 0x0022ff), (298, 0x0022ff), (299, 0x0022ff), (300, 0x0022ff),
    (308, 0xff5500), (309, 0xff5500), (313, 0xff5500), (314, 0xff5500), (315, 0xff5500),
    (324, 0x0022ff), (325, 0x0022ff), (331, 0x0022ff), (332, 0x0022ff), (340, 0xff5500),
    (341, 0xff5500), (344, 0xff5500), (345, 0xff5500), (346, 0xff5500), (356, 0x0022ff),
    (357, 0x0022ff), (362, 0x0022ff), (363, 0x0022ff), (364, 0x0022ff), (372, 0xff5500),
    (373, 0xff5500), (375, 0xff5500), (376, 0xff5500), (377, 0xff5500), (388, 0x0022ff),
    (389, 0x0022ff), (390, 0x0022ff), (391, 0x0022ff), (392, 0x0022ff), (393, 0x0022ff),
    (394, 0x0022ff), (395, 0x0022ff), (404, 0xff5500), (405, 0xff5500), (407, 0xff5500),
    (408, 0xff5500), (409, 0xff5500), (410, 0xff5500), (411, 0xff5500), (412, 0xff5500),
    (413, 0xff5500), (420, 0x0022ff), (421, 0x0022ff), (422, 0x0022ff), (423, 0x0022ff),
    (424, 0x0022ff), (425, 0x0022ff), (426, 0x0022ff), (436, 0xff5500), (437, 0xff5500),
    (439, 0xff5500), (440, 0xff5500), (441, 0xff5500), (442, 0xff5500), (443, 0xff5500),
    (444, 0xff5500), (445, 0xff5500), (584, 0x00ff22), (585, 0x00ff22), (615, 0x00ff22),
    (616, 0x00ff22), (617, 0x00ff22), (646, 0x00ff22), (647, 0x00ff22), (648, 0x00ff22),
    (649, 0x00ff22), (680, 0x00ff22), (681, 0x00ff22), (695, 0xff0055), (696, 0xff0055),
    (712, 0x00ff22), (713, 0x00ff22), (727, 0xff0055), (728, 0xff0055), (744, 0x00ff22),
    (745, 0x00ff22), (759, 0xff0055), (760, 0xff0055), (776, 0x00ff22), (777, 0x00ff22),
    (788, 0xff0055), (789, 0xff0055), (790, 0xff0055), (791, 0xff0055), (792, 0xff0055),
    (793, 0xff0055), (794, 0xff0055), (795, 0xff0055), (808, 0x00ff22), (809, 0x00ff22),
    (820, 0xff0055), (821, 0xff0055), (822, 0xff0055), (823, 0xff0055), (824, 0xff0055),
    (825, 0xff0055), (826, 0xff0055), (827, 0xff0055), (840, 0x00ff22), (841, 0x00ff22),
    (855, 0xff0055), (856, 0xff0055), (872, 0x00ff22), (873, 0x00ff22), (887, 0xff0055),
    (888, 0xff0055), (904, 0x00ff22), (905, 0x00ff22), (919, 0xff0055), (920, 0xff0055),
    (936, 0x00ff22), (937, 0x00ff22),
];

const EXPECTED_SCROLL_16X8_1_FRAME0: &[(usize, u32)] = &[
];

const EXPECTED_SCROLL_16X8_1_FRAME1: &[(usize, u32)] = &[
    (31, 0xffffff),
];

const EXPECTED_SCROLL_16X8_1_FRAME2: &[(usize, u32)] = &[
    (30, 0xffffff), (31, 0xffffff), (47, 0xffffff), (63, 0xffffff), (79, 0xffffff), (95, 0xffffff),
    (111, 0xffffff),
];

}

// -- manager --

pub const IDLE_READY: &str = "ledIdleReady";
pub const IDLE_DONE: &str = "ledIdleDone";
pub const IDLE_RACING: &str = "ledIdleRacing";

// Event names from eventmanager.py Evt (the subset LED effect wiring uses).
const EVT_ALL: &str = "all";
const EVT_SHUTDOWN: &str = "shutdown";
const EVT_STARTUP: &str = "startup";
const EVT_MESSAGE_STANDARD: &str = "messageStandard";
const EVT_MESSAGE_INTERRUPT: &str = "messageInterrupt";
const EVT_RACE_STAGE: &str = "raceStage";
const EVT_RACE_START: &str = "raceStart";
const EVT_RACE_FINISH: &str = "raceFinish";
const EVT_RACE_STOP: &str = "raceStop";
const EVT_RACE_WIN: &str = "raceWin";
const EVT_RACE_LAP_RECORDED: &str = "raceLapRecorded";
const EVT_LAPS_CLEAR: &str = "lapsClear";
const EVT_CROSSING_ENTER: &str = "crossingEnter";
const EVT_CROSSING_EXIT: &str = "crossingExit";
const EVT_CLUSTER_JOIN: &str = "clusterJoin";

/// LEDEvent.configurable_events (led_event_manager.py).
const CONFIGURABLE_EVENTS: &[(&str, &str)] = &[
    (EVT_RACE_STAGE, "Race Staging"),
    (EVT_RACE_START, "Race Start"),
    (EVT_RACE_FINISH, "Race Finish"),
    (EVT_RACE_STOP, "Race Stop"),
    (EVT_LAPS_CLEAR, "Save/Clear Laps"),
    (EVT_CROSSING_ENTER, "Gate Entrance"),
    (EVT_CROSSING_EXIT, "Gate Exit"),
    (EVT_RACE_LAP_RECORDED, "Lap Recorded"),
    (EVT_RACE_WIN, "Race Winner Declared"),
    (EVT_MESSAGE_STANDARD, "Message (Normal)"),
    (EVT_MESSAGE_INTERRUPT, "Message (Priority)"),
    (EVT_STARTUP, "Server Startup"),
    (EVT_CLUSTER_JOIN, "Joined Timer Cluster"),
    (IDLE_READY, "Idle: System Ready"),
    (IDLE_RACING, "Idle: Racing"),
    (IDLE_DONE, "Idle: Race Stopped"),
];

/// LEDEffect.valid_events: which events an effect may be wired to, its
/// priority in the picker (recommended first) and whether it is offered in
/// the manual effect list (`valid_events.get('manual', True)`).
#[derive(Clone, Copy)]
struct ValidEvents {
    manual: bool,
    include: &'static [&'static str],
    exclude: &'static [&'static str],
    recommended: &'static [&'static str],
}

impl ValidEvents {
    const fn new() -> Self {
        ValidEvents {
            manual: true,
            include: &[],
            exclude: &[],
            recommended: &[],
        }
    }
    const fn manual(mut self, manual: bool) -> Self {
        self.manual = manual;
        self
    }
    const fn include(mut self, list: &'static [&'static str]) -> Self {
        self.include = list;
        self
    }
    const fn exclude(mut self, list: &'static [&'static str]) -> Self {
        self.exclude = list;
        self
    }
    const fn recommended(mut self, list: &'static [&'static str]) -> Self {
        self.recommended = list;
        self
    }
}

impl Default for ValidEvents {
    fn default() -> Self {
        ValidEvents::new()
    }
}

type EffectFn = fn(&mut Strip, &Value, &Terminator);
type CharFn = fn(&mut Strip, &Value, &Terminator, &CharContext);

#[derive(Clone, Copy)]
enum EffectHandler {
    Strip(EffectFn),
    Char(CharFn),
}

struct EffectDef {
    label: &'static str,
    handler: EffectHandler,
    default_args: Value,
    valid_events: ValidEvents,
}

pub struct LedManager {
    strip: Arc<Mutex<Strip>>,
    effects: HashMap<String, EffectDef>,
    events: Mutex<HashMap<String, String>>,
    running: Mutex<Option<Terminator>>,
    /// Full config.json (LED section): the character effects read LED_COUNT,
    /// LED_ROWS, PANEL_ROTATE and INVERTED_PANEL_ROWS like RHAPI.config.
    config: Value,
}

impl LedManager {
    /// Builds the manager with the strip chosen from the LED config
    /// (get_pixel_interface chain: serial controller -> WS2812 SPI -> ANSI),
    /// registering the bundled strip and character effects (the Python
    /// plugins register through Evt.LED_INITIALIZE; discover() only adds
    /// textLapGrid when LED_ROWS >= 16).
    pub fn new(config: &Value) -> LedManager {
        let brightness = config
            .get("LED")
            .and_then(|l| l.get("ledBrightness"))
            .and_then(|v| v.as_u64())
            .unwrap_or(32) as u8;
        let strip = Strip::new_from_config(config, brightness);
        let mut mgr = LedManager {
            strip: Arc::new(Mutex::new(strip)),
            effects: HashMap::new(),
            events: Mutex::new(HashMap::new()),
            running: Mutex::new(None),
            config: config.clone(),
        };
        mgr.register_builtin_effects(config);
        mgr
    }

    fn register(
        &mut self,
        name: &str,
        label: &'static str,
        handler: EffectHandler,
        default_args: Value,
        valid: ValidEvents,
    ) {
        self.effects.insert(
            name.to_string(),
            EffectDef {
                label,
                handler,
                default_args,
                valid_events: valid,
            },
        );
    }

    fn register_strip(
        &mut self,
        name: &str,
        label: &'static str,
        handler: EffectFn,
        default_args: Value,
        valid: ValidEvents,
    ) {
        self.register(name, label, EffectHandler::Strip(handler), default_args, valid);
    }

    fn register_char(
        &mut self,
        name: &str,
        label: &'static str,
        handler: CharFn,
        default_args: Value,
        valid: ValidEvents,
    ) {
        self.register(name, label, EffectHandler::Char(handler), default_args, valid);
    }

    fn register_builtin_effects(&mut self, config: &Value) {
        // manager built-ins (LEDEventManager.__init__)
        self.register(
            "hold",
            "Hold",
            EffectHandler::Strip(|_, _, _| {}),
            json!({"preventIdle": true}),
            ValidEvents::new()
                .include(&[EVT_SHUTDOWN, IDLE_DONE, IDLE_READY, IDLE_RACING])
                .exclude(&[EVT_STARTUP])
                .recommended(&[EVT_ALL]),
        );
        self.register(
            "none",
            "No Effect",
            EffectHandler::Strip(|_, _, _| {}),
            json!({}),
            ValidEvents::new()
                .manual(false)
                .exclude(&[EVT_STARTUP])
                .recommended(&[EVT_ALL]),
        );

        // strip handler effects (rh_led_handler_strip.discover())
        self.register_strip(
            "stripColor",
            "Color/Pattern (Args)",
            show_color,
            json!({"time": 4}),
            ValidEvents::new().manual(false).exclude(&[EVT_ALL]),
        );
        self.register_strip(
            "stripColorSolid",
            "Solid",
            show_color,
            json!({"time": 4}),
            ValidEvents::new().recommended(&[EVT_RACE_START, EVT_RACE_STOP]),
        );
        self.register_strip(
            "stripColor1_1",
            "Pattern 1-1",
            show_color,
            json!({"pattern": [1, 1], "time": 4}),
            ValidEvents::new(),
        );
        self.register_strip(
            "stripColor1_2",
            "Pattern 1-2",
            show_color,
            json!({"pattern": [1, 2], "time": 4}),
            ValidEvents::new(),
        );
        self.register_strip(
            "stripColor2_1",
            "Pattern 2-1",
            show_color,
            json!({"pattern": [2, 1], "time": 4}),
            ValidEvents::new().recommended(&[EVT_RACE_STAGE]),
        );
        self.register_strip(
            "stripColor4_4",
            "Pattern 4-4",
            show_color,
            json!({"pattern": [4, 4], "time": 4}),
            ValidEvents::new().recommended(&[EVT_RACE_FINISH]),
        );
        self.register_strip(
            "stripStaging",
            "Staging Pulse 2-1",
            fade,
            json!({"pattern": [2, 1], "ontime": 0, "steps": 0, "outSteps": 10, "time": 2}),
            ValidEvents::new()
                .manual(false)
                .include(&[EVT_RACE_STAGE])
                .exclude(&[EVT_ALL])
                .recommended(&[EVT_RACE_STAGE]),
        );
        self.register_strip(
            "stripChase1_2",
            "Chase Pattern 1-2",
            chase,
            json!({"pattern": [1, 2], "speedDelay": 50, "iterations": 5}),
            ValidEvents::new(),
        );
        self.register_strip(
            "stripChase2_1",
            "Chase Pattern 2-1",
            chase,
            json!({"pattern": [2, 1], "speedDelay": 50, "iterations": 5}),
            ValidEvents::new(),
        );
        self.register_strip(
            "stripChase4_4",
            "Chase Pattern 4-4",
            chase,
            json!({"pattern": [4, 4], "speedDelay": 50, "iterations": 5}),
            ValidEvents::new(),
        );
        self.register_strip(
            "rainbow",
            "Rainbow",
            rainbow,
            json!({"time": 4}),
            ValidEvents::new().include(&[IDLE_DONE, IDLE_READY, IDLE_RACING]),
        );
        self.register_strip(
            "rainbowCycle",
            "Rainbow Cycle",
            rainbow_cycle,
            json!({}),
            ValidEvents::new().include(&[IDLE_DONE, IDLE_READY, IDLE_RACING]),
        );
        self.register_strip(
            "stripWipe",
            "Wipe",
            color_wipe,
            json!({"speedDelay": 3, "time": 2}),
            ValidEvents::new(),
        );
        self.register_strip(
            "stripFadeIn",
            "Fade In",
            fade,
            json!({"steps": 50, "outSteps": 0, "speedDelay": 10, "onTime": 0, "offTime": 0, "iterations": 1, "time": 4}),
            ValidEvents::new(),
        );
        self.register_strip(
            "stripPulse",
            "Pulse 3x",
            fade,
            json!({"steps": 10, "outSteps": 10, "speedDelay": 1, "onTime": 10, "offTime": 10, "iterations": 3, "time": 3}),
            ValidEvents::new(),
        );
        self.register_strip(
            "stripFadeOut",
            "Fade Out",
            fade,
            json!({"steps": 10, "outSteps": 128, "speedDelay": 1, "onTime": 0, "offTime": 0, "iterations": 1, "time": 4}),
            ValidEvents::new(),
        );
        self.register_strip(
            "stripBlink",
            "Blink 3x",
            fade,
            json!({"steps": 1, "speedDelay": 1, "onTime": 100, "offTime": 100, "iterations": 3, "time": 3}),
            ValidEvents::new(),
        );
        self.register_strip(
            "stripSparkle",
            "Sparkle",
            sparkle,
            json!({"chance": 1.0, "decay": 0.95, "speedDelay": 10, "iterations": 50, "time": 0}),
            ValidEvents::new(),
        );
        self.register_strip(
            "stripMeteor",
            "Meteor Fall",
            meteor,
            json!({"meteorSize": 10, "decay": 0.75, "randomDecay": true, "speedDelay": 1, "time": 0}),
            ValidEvents::new(),
        );
        self.register_strip(
            "stripScanner",
            "Scanner",
            larson_scanner,
            json!({"returnDelay": 50, "iterations": 3, "time": 0}),
            ValidEvents::new(),
        );
        self.register_strip(
            "clear",
            "Turn Off",
            clear,
            json!({"time": 8}),
            ValidEvents::new()
                .manual(false)
                .include(&[IDLE_DONE, IDLE_READY, IDLE_RACING])
                .recommended(&[EVT_ALL]),
        );

        // character handler effects (rh_led_handler_character.discover()) —
        // every effect except textLapGrid has manual=False
        self.register_char(
            "textLapNumber",
            "Text: Lap Count",
            data_handler,
            json!({"data": "lap_number", "time": 4}),
            ValidEvents::new()
                .manual(false)
                .include(&[EVT_RACE_LAP_RECORDED])
                .exclude(&[EVT_ALL])
                .recommended(&[EVT_RACE_LAP_RECORDED]),
        );
        self.register_char(
            "textLapTime",
            "Text: Lap Time",
            data_handler,
            json!({"data": "lap_time", "time": 4}),
            ValidEvents::new()
                .manual(false)
                .include(&[EVT_RACE_LAP_RECORDED])
                .exclude(&[EVT_ALL])
                .recommended(&[EVT_RACE_LAP_RECORDED]),
        );
        self.register_char(
            "textPosition",
            "Text: Position",
            data_handler,
            json!({"data": "position", "time": 4}),
            ValidEvents::new()
                .manual(false)
                .include(&[EVT_RACE_LAP_RECORDED])
                .exclude(&[EVT_ALL])
                .recommended(&[EVT_RACE_LAP_RECORDED]),
        );
        self.register_char(
            "scrollLapTime",
            "Text Scroll: Lap Time",
            scroll_text,
            json!({"data": "lap_time", "time": 2}),
            ValidEvents::new()
                .manual(false)
                .include(&[EVT_RACE_LAP_RECORDED])
                .exclude(&[EVT_ALL])
                .recommended(&[EVT_RACE_LAP_RECORDED]),
        );
        self.register_char(
            "textMessage",
            "Text Scroll: Message",
            scroll_text,
            json!({"data": "message", "time": 0}),
            ValidEvents::new()
                .manual(false)
                .include(&[
                    EVT_MESSAGE_INTERRUPT,
                    EVT_MESSAGE_STANDARD,
                    EVT_STARTUP,
                    EVT_CLUSTER_JOIN,
                ])
                .exclude(&[EVT_ALL])
                .recommended(&[
                    EVT_MESSAGE_INTERRUPT,
                    EVT_MESSAGE_STANDARD,
                    EVT_STARTUP,
                    EVT_CLUSTER_JOIN,
                ]),
        );
        self.register_char(
            "textRaceWin",
            "Text Scroll: Race Winner",
            scroll_text,
            json!({"data": "message", "time": 2}),
            ValidEvents::new()
                .manual(false)
                .include(&[EVT_RACE_WIN])
                .exclude(&[EVT_ALL])
                .recommended(&[EVT_RACE_WIN]),
        );
        self.register_char(
            "textStaging",
            "Text: Countdown",
            data_handler,
            json!({"data": "staging", "time": 5}),
            ValidEvents::new()
                .manual(false)
                .include(&[EVT_RACE_STAGE])
                .exclude(&[EVT_ALL])
                .recommended(&[EVT_RACE_STAGE]),
        );
        // discover(): only a panel with 16+ rows gets the 4-seat grid
        if panel_cfg_int(config, "LED_ROWS", 1) >= 16 {
            self.register_char(
                "textLapGrid",
                "Text: 4-Seat Lap Count",
                multi_lap_grid,
                json!({"time": 4}),
                ValidEvents::new()
                    .include(&[IDLE_DONE, IDLE_RACING])
                    .recommended(&[
                        EVT_RACE_STAGE,
                        EVT_RACE_LAP_RECORDED,
                        EVT_RACE_FINISH,
                        EVT_RACE_WIN,
                        EVT_RACE_STOP,
                    ]),
            );
        }
    }

    pub fn effect_names(&self) -> Vec<String> {
        self.effects.keys().cloned().collect()
    }

    /// Python emit_led_effects(): effects selectable on the run/settings page
    /// (valid_events.get('manual', True)).
    pub fn manual_effect_list(&self) -> Vec<Value> {
        let mut list: Vec<Value> = self
            .effects
            .iter()
            .filter(|(_, def)| def.valid_events.manual)
            .map(|(name, def)| json!({"name": name, "label": def.label}))
            .collect();
        list.sort_by(|a, b| a["label"].as_str().cmp(&b["label"].as_str()));
        list
    }

    /// Python emit_led_effect_setup(): for every configurable event, the
    /// effects valid for it — recommended ones first (label prefixed with
    /// "* "), each group sorted by label.
    pub fn effect_setup_payload(&self) -> Value {
        let mut events = Vec::new();
        for (event, label) in CONFIGURABLE_EVENTS {
            let selected = self.get_event_effect(event);
            let mut recommended: Vec<Value> = Vec::new();
            let mut normal: Vec<Value> = Vec::new();
            for (name, def) in &self.effects {
                let valid = &def.valid_events;
                let valid_for_event = valid.include.contains(event)
                    || (![EVT_SHUTDOWN, IDLE_DONE, IDLE_RACING, IDLE_READY].contains(event)
                        && !valid.exclude.contains(event)
                        && !valid.exclude.contains(&EVT_ALL));
                if !valid_for_event {
                    continue;
                }
                if valid.recommended.contains(event) || valid.recommended.contains(&EVT_ALL) {
                    recommended.push(json!({"name": name, "label": format!("* {}", def.label)}));
                } else {
                    normal.push(json!({"name": name, "label": def.label}));
                }
            }
            recommended.sort_by(|a, b| a["label"].as_str().cmp(&b["label"].as_str()));
            normal.sort_by(|a, b| a["label"].as_str().cmp(&b["label"].as_str()));
            let mut effects = recommended;
            effects.extend(normal);
            events.push(json!({
                "event": event,
                "label": label,
                "selected": selected,
                "effects": effects,
            }));
        }
        json!({ "events": events })
    }

    /// Assigns an effect to an event; 'none' unbinds (setEventEffect).
    pub fn set_event_effect(&self, event: &str, name: &str) -> bool {
        if !self.effects.contains_key(name) {
            return false;
        }
        self.events
            .lock()
            .unwrap()
            .insert(event.to_string(), name.to_string());
        true
    }

    pub fn get_event_effect(&self, event: &str) -> Option<String> {
        self.events.lock().unwrap().get(event).cloned()
    }

    /// Runs the effect bound to the event, stopping any running effect
    /// first (activateEffect).  Args override the effect's defaults.
    /// Python subscribed these handlers at priority 150 (led_event_manager
    /// Events.on(event, 'LED', activateEffect, args, 150)); the Rust port
    /// calls trigger() at the same lifecycle points.
    pub fn trigger(&self, event: &str, args: &Value) {
        self.trigger_inner(None, event, args);
    }

    /// trigger() with the live state available to the character effects
    /// (Python handlers always received RHAPI on the event args).
    pub fn trigger_with_state(&self, state: &SharedState, event: &str, args: &Value) {
        self.trigger_inner(Some(state.clone()), event, args);
    }

    fn trigger_inner(&self, state: Option<SharedState>, event: &str, args: &Value) {
        let name = match self.events.lock().unwrap().get(event).cloned() {
            Some(n) => n,
            None => return,
        };
        let def = match self.effects.get(&name) {
            Some(d) => d,
            None => return,
        };
        // stop the running effect
        if let Some(prev) = self.running.lock().unwrap().take() {
            prev.set_terminate();
        }
        let mut merged = def.default_args.clone();
        if let (Some(m), Some(a)) = (merged.as_object_mut(), args.as_object()) {
            for (k, v) in a {
                m.insert(k.clone(), v.clone());
            }
        }
        let term = Terminator::default();
        let strip = self.strip.clone();
        let handler = def.handler;
        let config = self.config.clone();
        self.running.lock().unwrap().replace(term.clone());
        spawn_effect_task(move || match handler {
            EffectHandler::Strip(f) => {
                let mut strip_guard = strip.lock().unwrap();
                f(&mut strip_guard, &merged, &term);
            }
            EffectHandler::Char(f) => {
                // The snapshot is taken on the effect thread so the caller
                // (which may hold a lock) never waits on the DB/race locks.
                let snapshot = state.as_ref().map(|s| LedSnapshot::from_state(s));
                let ctx = CharContext {
                    config: &config,
                    snapshot: snapshot.as_ref(),
                };
                let mut strip_guard = strip.lock().unwrap();
                f(&mut strip_guard, &merged, &term, &ctx);
            }
        });
        debug!("LED effect '{}' triggered by {}", name, event);
    }

    /// Runs the idle effect for the current race status, if configured
    /// (get_idle_fn chaining in Python).
    #[allow(dead_code)] // headless callers/tests; the server uses the _with_state form
    pub fn trigger_idle(&self, race_status: i64) {
        self.trigger_idle_inner(None, race_status);
    }

    pub fn trigger_idle_with_state(&self, state: &SharedState, race_status: i64) {
        self.trigger_idle_inner(Some(state.clone()), race_status);
    }

    fn trigger_idle_inner(&self, state: Option<SharedState>, race_status: i64) {
        let event = match race_status {
            2 => IDLE_DONE,
            0 => IDLE_READY,
            1 => IDLE_RACING,
            _ => return,
        };
        if let Some(name) = self.get_event_effect(event) {
            if name != "none" {
                match state {
                    Some(st) => self.trigger_with_state(&st, event, &json!({})),
                    None => self.trigger(event, &json!({})),
                }
            }
        }
    }

    /// manager.clear(): turn the strip off (Python: set LED_MANUAL to 'clear'
    /// and trigger it with {time: null, preventIdle: true}).
    pub fn clear(&self) {
        self.set_event_effect("LED_MANUAL", "clear");
        self.trigger("LED_MANUAL", &json!({"time": null, "preventIdle": true}));
    }

    /// Live brightness change (Python: LedStripObj.setBrightness + show).
    pub fn set_brightness(&self, level: u8) {
        if let Ok(mut strip) = self.strip.lock() {
            strip.set_brightness(level);
            strip.show();
        }
    }

    /// Applies saved effect assignments (config LED.ledEffects) and the
    /// Python defaults (init_LED_effects).
    pub fn apply_assignments(&self, saved: Option<&Value>) {
        let defaults = json!({
            "raceStage": "stripColor2_1",
            "raceStart": "stripColorSolid",
            "raceFinish": "stripColor4_4",
            "raceStop": "stripColorSolid",
            "lapsClear": "clear",
            "crossingEnter": "stripSparkle",
            "crossingExit": "none",
            "raceLapRecorded": "none",
            "raceWin": "none",
            "messageStandard": "none",
            "messageInterrupt": "none",
            "startup": "rainbowCycle",
            "shutdown": "clear",
            IDLE_DONE: "clear",
            IDLE_READY: "clear",
            IDLE_RACING: "clear",
        });
        let mut effects = defaults.as_object().unwrap().clone();
        if let Some(saved_map) = saved.and_then(|v| v.as_object()) {
            for (k, v) in saved_map {
                if let Some(name) = v.as_str() {
                    effects.insert(k.clone(), json!(name));
                }
            }
        }
        self.set_event_effect("manualColor", "stripColor");
        for (event, name) in &effects {
            if let Some(name) = name.as_str() {
                self.set_event_effect(event, name);
            }
        }
    }
}
