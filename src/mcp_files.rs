use std::{io::Read, path::Path};

use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

use crate::{config::Config, db::canonical_workspace_path, workspace_files};

pub const MAX_PATHS: usize = 16;
pub const MAX_AUDIO_BYTES: u64 = 16 * 1024 * 1024;

pub fn read(config: &Config, workspace: &str, paths: &Value, audio: bool) -> Result<Value> {
    if !workspace.starts_with('/') || workspace.len() > 4096 || workspace.contains('\0') {
        bail!("workspace_id must be an absolute folder path");
    }
    let root = canonical_workspace_path(config, Path::new(workspace))?;
    let paths = paths
        .as_array()
        .filter(|paths| (1..=MAX_PATHS).contains(&paths.len()))
        .context("paths must contain 1 to 16 file paths")?;
    let mut remaining = if audio {
        MAX_AUDIO_BYTES
    } else {
        workspace_files::TEXT_LIMIT
    };
    let mut files = Vec::with_capacity(paths.len());
    let mut content = Vec::with_capacity(paths.len());
    for path in paths {
        let path = path
            .as_str()
            .filter(|p| !p.is_empty())
            .context("each path must be a nonempty string")?;
        let (file, _, _) = workspace_files::open_in_root(root.clone(), path)
            .with_context(|| format!("open {path:?}"))?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            bail!("{path:?} must be a regular file");
        }
        if metadata.len() > remaining {
            bail!("{path:?} exceeds the remaining byte budget ({remaining} bytes)");
        }
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        file.take(remaining + 1)
            .read_to_end(&mut bytes)
            .with_context(|| format!("read {path:?}"))?;
        let size = bytes.len() as u64;
        if size > remaining {
            bail!("{path:?} exceeds the remaining byte budget ({remaining} bytes)");
        }
        remaining -= size;
        let mime = if audio {
            let mime = audio_mime(&bytes)
                .with_context(|| format!("{path:?} is not a supported audio file"))?;
            content.push(json!({"type":"audio","mimeType":mime,"data":STANDARD.encode(bytes)}));
            mime
        } else {
            let text =
                String::from_utf8(bytes).with_context(|| format!("{path:?} is not UTF-8 text"))?;
            if text.contains('\0') {
                bail!("{path:?} contains NUL bytes");
            }
            content.push(json!({"type":"text","text":text}));
            "text/plain; charset=utf-8"
        };
        files.push(json!({"path":path,"bytes":size,"mime_type":mime}));
    }
    Ok(
        json!({"content":content,"structuredContent":{"workspace_id":root,"files":files},"isError":false}),
    )
}

fn audio_mime(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [
            b'R',
            b'I',
            b'F',
            b'F' | b'X',
            _,
            _,
            _,
            _,
            b'W',
            b'A',
            b'V',
            b'E',
            ..,
        ] => Some("audio/wav"),
        [b'f', b'L', b'a', b'C', ..] => Some("audio/flac"),
        [b'O', b'g', b'g', b'S', ..] => Some("audio/ogg"),
        [
            _,
            _,
            _,
            _,
            b'f',
            b't',
            b'y',
            b'p',
            b'M',
            b'4',
            b'A',
            b' ',
            ..,
        ] => Some("audio/mp4"),
        [b'I', b'D', b'3', ..] => Some("audio/mpeg"),
        [0xff, second, ..] if second & 0xf6 == 0xf0 => Some("audio/aac"),
        [0xff, second, ..] if second & 0xe6 == 0xe2 => Some("audio/mpeg"),
        _ => None,
    }
}
