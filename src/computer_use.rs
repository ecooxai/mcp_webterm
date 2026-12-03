use std::{
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use image::{ExtendedColorType, codecs::jpeg::JpegEncoder};
use serde::Deserialize;
use serde_json::{Value, json};
use x11rb::{
    connection::Connection,
    protocol::{
        xproto::{self as x, ConnectionExt as _},
        xtest::ConnectionExt as _,
    },
    rust_connection::RustConnection,
};
use xkeysym::{Keysym, key};

pub const DISPLAY_PATTERN: &str = r"^:[0-9]{1,5}(\.[0-9]{1,3})?$";
pub const MAX_POINTS: usize = 64;
pub const MAX_CLICK_POINTS: usize = 12;
pub const MAX_TEXT: usize = 4096;
pub const MAX_CHORDS: usize = 32;
const MAX_PIXELS: usize = 32 * 1024 * 1024;

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct Point {
    x: i16,
    y: i16,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Button {
    #[default]
    Left = 1,
    Middle = 2,
    Right = 3,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Direction {
    Up = 4,
    Down = 5,
    Left = 6,
    Right = 7,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Screenshot {},
    Move {
        x: i16,
        y: i16,
    },
    Click {
        x: Option<i16>,
        y: Option<i16>,
        points: Option<Vec<Point>>,
        #[serde(default)]
        button: Button,
        count: Option<u8>,
    },
    Scroll {
        x: Option<i16>,
        y: Option<i16>,
        direction: Direction,
        ticks: Option<u8>,
    },
    Drag {
        path: Vec<Point>,
        #[serde(default)]
        button: Button,
        duration_ms: Option<u16>,
    },
    Type {
        text: Option<String>,
        keys: Option<Chords>,
    },
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Chords {
    Single(String),
    Multiple(Vec<String>),
}

pub fn execute(display: &str, arguments: Value) -> Result<Value> {
    let action: Action =
        serde_json::from_value(arguments).context("invalid computer_use arguments")?;
    let local_display = display
        .strip_prefix(':')
        .context("display must be a local X11 display such as :0 or :1.0")?;
    let (display_number, screen) = local_display
        .split_once('.')
        .map_or((local_display, None), |(number, screen)| {
            (number, Some(screen))
        });
    let digits = |value: &str, max: usize| {
        !value.is_empty() && value.len() <= max && value.bytes().all(|byte| byte.is_ascii_digit())
    };
    ensure!(
        digits(display_number, 5) && screen.is_none_or(|s| digits(s, 3)),
        "display must be a local X11 display such as :0 or :1.0"
    );

    let (conn, screen_num) = RustConnection::connect(Some(display))
        .with_context(|| format!("connect to X11 display {display}"))?;
    let screen = &conn.setup().roots[screen_num];
    let geometry = conn.get_geometry(screen.root)?.reply()?;
    let desktop = Desktop {
        conn: &conn,
        screen,
        width: geometry.width,
        height: geometry.height,
    };
    if !matches!(action, Action::Screenshot {}) {
        conn.xtest_get_version(2, 2)?
            .reply()
            .context("X11 XTEST is required for input")?;
        desktop.apply(action)?;
    }
    // Checked input requests have been processed by X11 before starting the delay.
    thread::sleep(Duration::from_secs(1));
    desktop.screenshot(display)
}

struct Desktop<'a> {
    conn: &'a RustConnection,
    screen: &'a x::Screen,
    width: u16,
    height: u16,
}

impl Desktop<'_> {
    fn point(&self, x: i16, y: i16) -> Result<Point> {
        ensure!(
            x >= 0 && y >= 0 && (x as u16) < self.width && (y as u16) < self.height,
            "coordinates ({x}, {y}) are outside the {}×{} screen",
            self.width,
            self.height
        );
        Ok(Point { x, y })
    }

    fn event(&self, kind: u8, detail: u8, point: Point) -> Result<()> {
        let root = if kind == x::MOTION_NOTIFY_EVENT {
            self.screen.root
        } else {
            x11rb::NONE
        };
        self.conn
            .xtest_fake_input(kind, detail, x11rb::CURRENT_TIME, root, point.x, point.y, 0)?
            .check()?;
        Ok(())
    }

    fn move_to(&self, point: Point) -> Result<()> {
        self.event(x::MOTION_NOTIFY_EVENT, 0, point)
    }

    fn button(&self, button: u8, pressed: bool) -> Result<()> {
        let event = if pressed {
            x::BUTTON_PRESS_EVENT
        } else {
            x::BUTTON_RELEASE_EVENT
        };
        self.event(event, button, Point { x: 0, y: 0 })
    }

    fn key(&self, code: u8, pressed: bool) -> Result<()> {
        let event = if pressed {
            x::KEY_PRESS_EVENT
        } else {
            x::KEY_RELEASE_EVENT
        };
        self.event(event, code, Point { x: 0, y: 0 })
    }

    fn apply(&self, action: Action) -> Result<()> {
        match action {
            Action::Screenshot {} => Ok(()),
            Action::Move { x, y } => self.move_to(self.point(x, y)?),
            Action::Click {
                x,
                y,
                points,
                button,
                count,
            } => {
                let targets = match (x, y, points) {
                    (Some(x), Some(y), None) => {
                        let count = count.unwrap_or(1);
                        ensure!((1..=3).contains(&count), "click count must be 1–3");
                        vec![self.point(x, y)?; usize::from(count)]
                    }
                    (None, None, Some(points)) if count.is_none() => {
                        ensure!(
                            (2..=MAX_CLICK_POINTS).contains(&points.len()),
                            "click points must contain 2–{MAX_CLICK_POINTS} targets"
                        );
                        for point in &points {
                            self.point(point.x, point.y)?;
                        }
                        points
                    }
                    _ => bail!("click requires x and y with optional count, or points"),
                };
                for (index, target) in targets.into_iter().enumerate() {
                    if index > 0 {
                        thread::sleep(Duration::from_millis(70));
                    }
                    self.move_to(target)?;
                    self.button(button as u8, true)?;
                    self.button(button as u8, false)?;
                }
                Ok(())
            }
            Action::Scroll {
                x,
                y,
                direction,
                ticks,
            } => {
                let ticks = ticks.unwrap_or(3);
                ensure!((1..=30).contains(&ticks), "scroll ticks must be 1–30");
                match (x, y) {
                    (Some(x), Some(y)) => self.move_to(self.point(x, y)?)?,
                    (None, None) => (),
                    _ => bail!("scroll requires both x and y when specifying a position"),
                }
                let button = direction as u8;
                for _ in 0..ticks {
                    self.button(button, true)?;
                    self.button(button, false)?;
                }
                Ok(())
            }
            Action::Drag {
                path,
                button,
                duration_ms,
            } => {
                let duration = duration_ms.unwrap_or(500);
                ensure!(
                    (50..=3000).contains(&duration),
                    "drag duration_ms must be 50–3000"
                );
                ensure!(
                    (2..=MAX_POINTS).contains(&path.len()),
                    "drag path must have 2–{MAX_POINTS} points"
                );
                for point in &path {
                    self.point(point.x, point.y)?;
                }
                self.drag(&path, button as u8, duration)
            }
            Action::Type { text, keys } => self.type_input(text.as_deref(), keys),
        }
    }

    fn drag(&self, path: &[Point], button: u8, duration: u16) -> Result<()> {
        let segments = path.len() - 1;
        let steps = (usize::from(duration).div_ceil(16)).div_ceil(segments);
        self.move_to(path[0])?;
        self.button(button, true)?;
        let start = Instant::now();
        let motion = (|| {
            for index in 0..segments {
                let before = path[index.saturating_sub(1)];
                let start_point = path[index];
                let end = path[index + 1];
                let after = path[(index + 2).min(segments)];
                for step in 1..=steps {
                    let t = step as f64 / steps as f64;
                    let interpolate = |a: i16, b: i16, c: i16, d: i16, bound: u16| {
                        let [a, b, c, d] = [a, b, c, d].map(f64::from);
                        let value = b + 0.5
                            * t
                            * (c - a
                                + t * (2.0 * a - 5.0 * b + 4.0 * c - d
                                    + t * (3.0 * (b - c) + d - a)));
                        value
                            .round()
                            .clamp(0.0, f64::from((bound - 1).min(i16::MAX as u16)))
                            as i16
                    };
                    let elapsed = Duration::from_micros(
                        u64::from(duration) * 1000 * (index * steps + step) as u64
                            / (segments * steps) as u64,
                    );
                    thread::sleep(elapsed.saturating_sub(start.elapsed()));
                    self.move_to(Point {
                        x: interpolate(before.x, start_point.x, end.x, after.x, self.width),
                        y: interpolate(before.y, start_point.y, end.y, after.y, self.height),
                    })?;
                }
            }
            Ok(())
        })();
        motion.and(self.button(button, false))
    }

    fn type_input(&self, text: Option<&str>, keys: Option<Chords>) -> Result<()> {
        let text = text.unwrap_or_default();
        let keys = match keys {
            Some(Chords::Single(key)) => vec![key],
            Some(Chords::Multiple(keys)) if !keys.is_empty() => keys,
            Some(_) => bail!("keys must contain at least one chord"),
            None => vec![],
        };
        ensure!(
            !text.is_empty() || !keys.is_empty(),
            "type requires text or keys"
        );
        ensure!(
            text.chars().count() <= MAX_TEXT,
            "text must have at most {MAX_TEXT} characters"
        );
        ensure!(
            keys.len() <= MAX_CHORDS,
            "keys must have at most {MAX_CHORDS} chords"
        );

        let map = Keyboard::read(self.conn, self.screen.root)?;
        let strokes = text
            .chars()
            .map(|character| map.character(character))
            .chain(keys.iter().map(|chord| map.chord(chord)))
            .collect::<Result<Vec<_>>>()?;
        for stroke in strokes {
            let mut pressed = Vec::with_capacity(stroke.len());
            let press = stroke.into_iter().try_for_each(|code| {
                self.key(code, true)?;
                pressed.push(code);
                Ok(())
            });
            let release = pressed
                .into_iter()
                .rev()
                .fold(Ok(()), |result, code| result.and(self.key(code, false)));
            press.and(release)?;
        }
        Ok(())
    }

    fn screenshot(&self, display: &str) -> Result<Value> {
        // Read geometry again so a resize during the post-action delay is reflected.
        let root = self.screen.root;
        let geometry = self.conn.get_geometry(root)?.reply()?;
        let (width, height) = (usize::from(geometry.width), usize::from(geometry.height));
        ensure!(
            width * height <= MAX_PIXELS,
            "screenshot exceeds 32 megapixels"
        );
        let capture = self
            .conn
            .get_image(
                x::ImageFormat::Z_PIXMAP,
                root,
                0,
                0,
                geometry.width,
                geometry.height,
                u32::MAX,
            )?
            .reply()
            .context("capture X11 screen")?;
        let setup = self.conn.setup();
        let format = setup
            .pixmap_formats
            .iter()
            .find(|format| format.depth == capture.depth)
            .context("X11 image format unavailable")?;
        let visual = self
            .screen
            .allowed_depths
            .iter()
            .flat_map(|depth| &depth.visuals)
            .find(|visual| visual.visual_id == self.screen.root_visual)
            .context("X11 root visual unavailable")?;
        ensure!(
            visual.class == x::VisualClass::TRUE_COLOR,
            "screenshot requires an X11 TrueColor visual"
        );
        let bits = usize::from(format.bits_per_pixel);
        let pad = usize::from(format.scanline_pad);
        ensure!(
            matches!(bits, 8 | 16 | 24 | 32) && matches!(pad, 8 | 16 | 32),
            "unsupported X11 pixel format"
        );
        let stride = (width * bits).div_ceil(pad) * pad / 8;
        ensure!(
            capture.data.len() >= stride * height,
            "incomplete X11 image"
        );
        let masks = [visual.red_mask, visual.green_mask, visual.blue_mask];
        ensure!(
            masks.iter().all(|mask| *mask != 0),
            "invalid X11 color masks"
        );
        let little_endian = setup.image_byte_order == x::ImageOrder::LSB_FIRST;
        let mut rgb = Vec::with_capacity(width * height * 3);
        if little_endian && bits == 32 && masks == [0xff0000, 0x00ff00, 0x0000ff] {
            // The common 24-bit TrueColor X11 format stores each pixel as BGR plus padding.
            for row in capture.data.chunks_exact(stride).take(height) {
                for pixel in row.chunks_exact(4).take(width) {
                    rgb.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]);
                }
            }
        } else {
            let channels = masks.map(|mask| {
                let shift = mask.trailing_zeros();
                (mask, shift, u64::from(mask >> shift))
            });
            for row in capture.data.chunks_exact(stride).take(height) {
                for bytes in row.chunks_exact(bits / 8).take(width) {
                    let mut pixel = [0; 4];
                    let value = if little_endian {
                        pixel[..bytes.len()].copy_from_slice(bytes);
                        u32::from_le_bytes(pixel)
                    } else {
                        pixel[4 - bytes.len()..].copy_from_slice(bytes);
                        u32::from_be_bytes(pixel)
                    };
                    for (mask, shift, max) in channels {
                        let component = u64::from((value & mask) >> shift);
                        rgb.push(((component * 255 + max / 2) / max) as u8);
                    }
                }
            }
        }
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, crate::image_tool::JPEG_QUALITY).encode(
            &rgb,
            u32::from(geometry.width),
            u32::from(geometry.height),
            ExtendedColorType::Rgb8,
        )?;
        Ok(json!({
            "isError": false,
            "content": [{"type":"image", "mimeType":"image/jpeg", "data":STANDARD.encode(&jpeg)}],
            "structuredContent": {"display":display, "width":width, "height":height, "bytes":jpeg.len()}
        }))
    }
}

struct Keyboard {
    first: u8,
    columns: usize,
    symbols: Vec<u32>,
    caps_lock: bool,
}

impl Keyboard {
    fn read(conn: &RustConnection, root: x::Window) -> Result<Self> {
        let setup = conn.setup();
        let first = setup.min_keycode;
        let mapping = conn
            .get_keyboard_mapping(first, setup.max_keycode - first + 1)?
            .reply()?;
        ensure!(
            mapping.keysyms_per_keycode > 0,
            "empty X11 keyboard mapping"
        );
        let state = conn.query_pointer(root)?.reply()?.mask;
        Ok(Self {
            first,
            columns: usize::from(mapping.keysyms_per_keycode),
            symbols: mapping.keysyms,
            caps_lock: state.contains(x::KeyButMask::LOCK),
        })
    }

    fn find(&self, matches: impl Fn(Keysym) -> bool) -> Option<(u8, bool)> {
        for level in 0..self.columns.min(2) {
            for (index, row) in self.symbols.chunks_exact(self.columns).enumerate() {
                let symbol = row[level];
                if symbol != 0 && matches(Keysym::new(symbol)) {
                    return Some((self.first + index as u8, level == 1));
                }
            }
        }
        None
    }

    fn shift_code(&self) -> Result<u8> {
        self.find(|symbol| symbol.raw() == key::Shift_L)
            .map(|(code, _)| code)
            .context("left Shift is not mapped on the X11 keyboard")
    }

    fn character(&self, character: char) -> Result<Vec<u8>> {
        let symbol = match character {
            '\r' | '\n' => key::Return,
            '\t' => key::Tab,
            _ => Keysym::from_char(character).raw(),
        };
        let (code, shifted) = self
            .find(|candidate| candidate.raw() == symbol)
            .context("text contains a character unavailable in the base or Shift X11 keymap")?;
        let shifted = shifted ^ (self.caps_lock && character.is_alphabetic());
        if shifted {
            Ok(vec![self.shift_code()?, code])
        } else {
            Ok(vec![code])
        }
    }

    fn chord(&self, chord: &str) -> Result<Vec<u8>> {
        ensure!(
            (1..=64).contains(&chord.len()),
            "key chords must contain 1–64 bytes"
        );
        let mut parts = chord.split('+').peekable();
        let mut codes = Vec::new();
        while let Some(part) = parts.next() {
            let part = part.trim();
            let alias = match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => "Control_L",
                "shift" => "Shift_L",
                "alt" | "option" => "Alt_L",
                "super" | "meta" | "win" | "cmd" => "Super_L",
                "enter" => "Return",
                "esc" => "Escape",
                "backspace" => "BackSpace",
                "pageup" => "Page_Up",
                "pagedown" => "Page_Down",
                _ => part,
            };
            let (code, shifted) = self
                .find(|symbol| {
                    if alias.len() == 1 {
                        symbol
                            .key_char()
                            .is_some_and(|c| c.to_string().eq_ignore_ascii_case(alias))
                    } else {
                        symbol.name().is_some_and(|name| {
                            name.strip_prefix("XK_")
                                .unwrap_or(name)
                                .eq_ignore_ascii_case(alias)
                        })
                    }
                })
                .with_context(|| format!("unknown or unmapped X11 key {part:?}"))?;
            if parts.peek().is_some() {
                ensure!(
                    Keysym::new(self.symbols[usize::from(code - self.first) * self.columns])
                        .is_modifier_key(),
                    "only modifiers can precede the final key"
                );
            }
            if shifted {
                let shift = self.shift_code()?;
                if !codes.contains(&shift) {
                    codes.push(shift);
                }
            }
            ensure!(!codes.contains(&code), "duplicate key in chord");
            codes.push(code);
        }
        Ok(codes)
    }
}
