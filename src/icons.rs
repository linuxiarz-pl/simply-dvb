//! Channel icons: lookup in logo repositories, uploads, local cache.

use crate::app::State;
use crate::db::Channel;
use anyhow::{bail, Result};
use std::path::PathBuf;

/// "slug" variants of a channel name, e.g. "TVP1 HD" -> ["tvp1", "tvp-1", "tvp1-hd", ...].
pub fn slug_candidates(name: &str) -> Vec<String> {
    let lower: String = name
        .to_lowercase()
        .chars()
        .map(|c| match c {
            'ą' => 'a',
            'ć' => 'c',
            'ę' => 'e',
            'ł' => 'l',
            'ń' => 'n',
            'ó' => 'o',
            'ś' => 's',
            'ź' | 'ż' => 'z',
            '+' => ' ',
            c if c.is_alphanumeric() => c,
            _ => ' ',
        })
        .collect();
    let words: Vec<&str> = lower.split_whitespace().collect();
    let strip: Vec<&str> = words
        .iter()
        .copied()
        .filter(|w| !matches!(*w, "hd" | "sd" | "uhd" | "fhd" | "4k"))
        .collect();
    let mut out: Vec<String> = Vec::new();
    fn push(out: &mut Vec<String>, s: String) {
        if !s.is_empty() && !out.contains(&s) {
            out.push(s);
        }
    }
    for base in [&strip, &words] {
        let joined = base.join("-");
        push(&mut out, joined.clone());
        // split letters from digits: "tvp1" -> "tvp-1"
        let mut sep = String::new();
        let mut prev: Option<char> = None;
        for c in joined.chars() {
            if let Some(p) = prev {
                if (p.is_ascii_alphabetic() && c.is_ascii_digit())
                    || (p.is_ascii_digit() && c.is_ascii_alphabetic())
                {
                    sep.push('-');
                }
            }
            sep.push(c);
            prev = Some(c);
        }
        push(&mut out, sep);
        push(&mut out, base.concat());
    }
    for w in ["plus", "hd"] {
        if let Some(x) = out.first().cloned() {
            push(&mut out, format!("{x}-{w}"));
        }
    }
    out
}

pub fn icon_path(state: &State, channel_id: i64) -> PathBuf {
    state.data_path("icons").join(format!("{channel_id}.img"))
}

pub fn sniff_image(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"\x89PNG") {
        Some("image/png")
    } else if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if data.starts_with(b"GIF8") {
        Some("image/gif")
    } else if data.len() > 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        let head = String::from_utf8_lossy(&data[..data.len().min(512)]).to_lowercase();
        if head.contains("<svg") {
            Some("image/svg+xml")
        } else {
            None
        }
    }
}

const MAX_ICON: usize = 2 * 1024 * 1024;

pub async fn save_icon(state: &State, channel: &mut Channel, data: &[u8]) -> Result<()> {
    if data.len() > MAX_ICON {
        bail!("icon file is too large (max. 2 MiB)");
    }
    if sniff_image(data).is_none() {
        bail!("unsupported image format (PNG, JPEG, GIF, WebP, SVG)");
    }
    let path = icon_path(state, channel.id);
    tokio::fs::create_dir_all(path.parent().unwrap()).await?;
    tokio::fs::write(&path, data).await?;
    channel.icon = "local".into();
    state.db.update_channel(channel).await?;
    Ok(())
}

/// Progress of a background icon search started from the channel list.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct IconJob {
    pub running: bool,
    pub total: usize,
    pub done: usize,
    pub found: Vec<String>,
    pub missing: Vec<String>,
}

/// Looks up an icon for a channel in the configured sources. Returns the URL it was fetched from.
pub async fn find_icon(state: &State, channel: &mut Channel) -> Result<Option<String>> {
    let templates = state.settings().icon_sources;
    for t in templates {
        for slug in slug_candidates(&channel.name) {
            let url = t.replace("{slug}", &slug).replace("{name}", &channel.name);
            let Ok(mut resp) = state
                .http
                .get(&url)
                .timeout(std::time::Duration::from_secs(10))
                .send()
                .await
            else {
                continue;
            };
            if !resp.status().is_success() {
                continue;
            }
            let Ok(Some(body)) = crate::epg::read_limited(&mut resp, MAX_ICON).await else {
                continue;
            };
            if sniff_image(&body).is_some() {
                save_icon(state, channel, &body).await?;
                return Ok(Some(url));
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs() {
        let s = slug_candidates("TVP1 HD");
        assert_eq!(s[0], "tvp1");
        assert!(s.contains(&"tvp-1".to_string()));
        assert!(s.contains(&"tvp1-hd".to_string()));
        let p = slug_candidates("Polsat Śląsk");
        assert_eq!(p[0], "polsat-slask");
        let q = slug_candidates("TVN24 BiS");
        assert!(q.contains(&"tvn-24-bis".to_string()));
        assert_eq!(sniff_image(b"\x89PNG\r\n"), Some("image/png"));
        assert_eq!(sniff_image(b"<?xml?><svg xmlns"), Some("image/svg+xml"));
        assert_eq!(sniff_image(b"hello"), None);
    }
}
