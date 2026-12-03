use anyhow::{Context, Result, bail};
use serde_json::Value;

pub const MAX_KEYS: usize = 64;

pub fn append(input: &mut String, keys: &Value) -> Result<()> {
    if let Some(key) = keys.as_str() {
        return append_key(input, key);
    }
    let keys = keys
        .as_array()
        .filter(|keys| (1..=MAX_KEYS).contains(&keys.len()))
        .context("keys must be a key chord or a list of 1 to 64 key chords")?;
    for key in keys {
        append_key(input, key.as_str().context("each key must be a string")?)?;
    }
    Ok(())
}

fn append_key(input: &mut String, chord: &str) -> Result<()> {
    if chord.is_empty() || chord.len() > 64 {
        bail!("key chords must be 1 to 64 bytes");
    }
    let mut rest = chord;
    let (mut shift, mut alt, mut ctrl) = (false, false, false);
    while let Some((modifier, key)) = rest.split_once('+') {
        let flag = match modifier.to_ascii_lowercase().as_str() {
            "shift" => &mut shift,
            "alt" | "meta" => &mut alt,
            "ctrl" | "control" => &mut ctrl,
            _ => break,
        };
        if *flag {
            bail!("duplicate modifier in {chord:?}");
        }
        *flag = true;
        rest = key;
    }
    let modifier = 1 + u8::from(shift) + 2 * u8::from(alt) + 4 * u8::from(ctrl);
    let name = rest.to_ascii_lowercase();
    let cursor = match name.as_str() {
        "up" | "arrowup" => Some('A'),
        "down" | "arrowdown" => Some('B'),
        "right" | "arrowright" => Some('C'),
        "left" | "arrowleft" => Some('D'),
        "home" => Some('H'),
        "end" => Some('F'),
        "f1" => Some('P'),
        "f2" => Some('Q'),
        "f3" => Some('R'),
        "f4" => Some('S'),
        _ => None,
    };
    if let Some(key) = cursor {
        if modifier != 1 {
            input.push_str(&format!("\x1b[1;{modifier}{key}"));
        } else {
            input.push_str(if matches!(key, 'P'..='S') {
                "\x1bO"
            } else {
                "\x1b["
            });
            input.push(key);
        }
        return Ok(());
    }
    let tilde = match name.as_str() {
        "insert" => Some(2),
        "delete" | "del" => Some(3),
        "pageup" => Some(5),
        "pagedown" => Some(6),
        "f5" => Some(15),
        "f6" => Some(17),
        "f7" => Some(18),
        "f8" => Some(19),
        "f9" => Some(20),
        "f10" => Some(21),
        "f11" => Some(23),
        "f12" => Some(24),
        _ => None,
    };
    if let Some(code) = tilde {
        if modifier == 1 {
            input.push_str(&format!("\x1b[{code}~"));
        } else {
            input.push_str(&format!("\x1b[{code};{modifier}~"));
        }
        return Ok(());
    }
    if name == "tab" && shift {
        if modifier == 2 {
            input.push_str("\x1b[Z");
        } else {
            input.push_str(&format!("\x1b[1;{modifier}Z"));
        }
        return Ok(());
    }
    let key = match name.as_str() {
        "enter" | "return" => '\r',
        "esc" | "escape" => '\x1b',
        "tab" => '\t',
        "backspace" if ctrl => '\x08',
        "backspace" => '\x7f',
        "space" => ' ',
        _ => {
            let mut chars = rest.chars();
            let key = chars
                .next()
                .filter(|key| !key.is_control() && chars.next().is_none())
                .with_context(|| format!("unsupported key chord {chord:?}"))?;
            if shift { shifted(key) } else { key }
        }
    };
    let key = if ctrl {
        match key.to_ascii_uppercase() {
            ' ' | '@' | '2' => '\0',
            'A'..='Z' | '['..='_' => ((key.to_ascii_uppercase() as u8) & 0x1f) as char,
            '?' | '8' => '\x7f',
            '\x08' | '\t' | '\r' | '\x1b' => key,
            _ => bail!("unsupported control key chord {chord:?}"),
        }
    } else {
        key
    };
    if alt {
        input.push('\x1b');
    }
    input.push(key);
    Ok(())
}

fn shifted(key: char) -> char {
    const UNSHIFTED: &str = "`1234567890-=[]\\;',./";
    const SHIFTED: &str = "~!@#$%^&*()_+{}|:\"<>?";
    UNSHIFTED
        .chars()
        .zip(SHIFTED.chars())
        .find_map(|(plain, shifted)| (plain == key).then_some(shifted))
        .unwrap_or_else(|| key.to_ascii_uppercase())
}
