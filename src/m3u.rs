//! M3U playlist (format compatible with IPTV apps: tvg-id, tvg-logo, group-title).

use crate::db::Channel;

pub struct M3uOptions<'a> {
    pub base: &'a str,
    /// "hls" or "ts"
    pub format: &'a str,
    pub profile: &'a str,
    /// Authentication parameters appended to URLs (e.g. "token=abc").
    pub auth: &'a str,
}

fn attr(s: &str) -> String {
    s.replace('"', "'").replace(['\n', '\r'], " ")
}

pub fn build(channels: &[Channel], o: &M3uOptions) -> String {
    let q = |extra: &[(&str, &str)]| -> String {
        let mut parts: Vec<String> = Vec::new();
        for (k, v) in extra {
            if !v.is_empty() {
                parts.push(format!("{k}={v}"));
            }
        }
        if !o.auth.is_empty() {
            parts.push(o.auth.to_string());
        }
        if parts.is_empty() {
            String::new()
        } else {
            format!("?{}", parts.join("&"))
        }
    };
    let mut out = format!(
        "#EXTM3U url-tvg=\"{0}/epg.xml{1}\" x-tvg-url=\"{0}/epg.xml{1}\"\n",
        o.base,
        q(&[])
    );
    let profile = if o.profile == "pass" { "" } else { o.profile };
    for c in channels.iter().filter(|c| c.enabled) {
        let logo = if c.icon.is_empty() {
            String::new()
        } else {
            format!(" tvg-logo=\"{}/icons/{}.png{}\"", o.base, c.id, q(&[]))
        };
        let group = if c.grp.is_empty() {
            String::new()
        } else {
            format!(" group-title=\"{}\"", attr(&c.grp))
        };
        out.push_str(&format!(
            "#EXTINF:-1 tvg-id=\"{}\" tvg-chno=\"{}\" tvg-name=\"{}\"{}{},{}\n",
            attr(&c.xmltv_id()),
            c.number,
            attr(&c.name),
            logo,
            group,
            c.name.replace(['\n', '\r'], " ")
        ));
        let url = if o.format == "hls" {
            format!(
                "{}/hls/{}/index.m3u8{}",
                o.base,
                c.id,
                q(&[("profile", profile)])
            )
        } else {
            format!(
                "{}/stream/{}.ts{}",
                o.base,
                c.id,
                q(&[("profile", profile)])
            )
        };
        out.push_str(&url);
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ch(id: i64, n: i64, name: &str) -> Channel {
        Channel {
            id,
            number: n,
            name: name.into(),
            service_id: None,
            enabled: true,
            grp: "TV".into(),
            icon: "local".into(),
            epg_id: String::new(),
            share_token: None,
            share_enabled: false,
            created_at: 0,
        }
    }

    #[test]
    fn m3u_output() {
        let chans = vec![ch(5, 1, "TVP1 HD"), ch(6, 2, "Polsat \"News\"")];
        let s = build(
            &chans,
            &M3uOptions {
                base: "http://tv:9982",
                format: "hls",
                profile: "pass",
                auth: "token=abc",
            },
        );
        assert!(s.starts_with("#EXTM3U url-tvg=\"http://tv:9982/epg.xml?token=abc\""));
        assert!(s.contains("tvg-chno=\"1\" tvg-name=\"TVP1 HD\" tvg-logo=\"http://tv:9982/icons/5.png?token=abc\" group-title=\"TV\",TVP1 HD\nhttp://tv:9982/hls/5/index.m3u8?token=abc\n"));
        assert!(s.contains("tvg-name=\"Polsat 'News'\""));
        let t = build(
            &chans,
            &M3uOptions {
                base: "http://tv",
                format: "ts",
                profile: "aac",
                auth: "",
            },
        );
        assert!(t.contains("http://tv/stream/5.ts?profile=aac\n"));
    }
}
