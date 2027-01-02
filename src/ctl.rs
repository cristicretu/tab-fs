use anyhow::{Result, bail};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq)]
pub enum CtlCommand {
    Click { target: String, double: bool },
    Hover { target: String },
    Fill { target: String, value: String },
    Type { text: String },
    Select { target: String, value: String },
    Upload { target: String, path: String },
    Viewport {
        width: u32,
        height: u32,
        dpr: f64,
        mobile: bool,
    },
    ViewportReset,
    RecordStart {
        fps: u32,
        width: Option<u32>,
        height: Option<u32>,
        dpr: Option<f64>,
        cursor: bool,
        skip_loading: bool,
        idle_cap_ms: Option<u64>,
        plugin: Option<String>,
        plugin_args: Vec<(String, String)>,
    },
    RecordStop,
    RecordPause,
    RecordResume,
    RecordSpeed {
        multiplier: u32,
        badge: Option<String>,
    },
    RecordCue {
        kind: String,
        value: Option<String>,
        target: Option<String>,
        zoom: Option<f64>,
    },
    Shortcut {
        keys: Vec<String>,
    },
    Key { key: String },
    Goto { url: String, fast: bool },
    Headers { headers: BTreeMap<String, String> },
    InitScript { source: String },
    ClearCookies,
    ClearOrigin { origin: Option<String> },
    Gc,
    Scroll {
        direction: String,
        amount: f64,
        smooth: bool,
        duration_ms: Option<u64>,
    },
    WaitText { text: String, timeout_ms: u64 },
    WaitMs { ms: u64 },
    Back,
    Forward,
    Reload,
    Focus,
    Close,
    Refresh,
}

pub fn parse_ctl_lines(input: &str) -> Result<Vec<CtlCommand>> {
    let mut cmds = Vec::new();
    for raw_line in input.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        cmds.push(parse_ctl_command(line)?);
    }
    Ok(cmds)
}

pub fn parse_ctl_command(line: &str) -> Result<CtlCommand> {
    let line = line.trim();
    if line.is_empty() {
        bail!("empty command");
    }

    let (verb, rest) = split_first_token(line);
    let rest = rest.trim();

    match verb.to_ascii_lowercase().as_str() {
        "click" => {
            if rest.is_empty() {
                bail!("usage: click <@eN | selector | x,y>");
            }
            Ok(CtlCommand::Click {
                target: strip_quotes(rest),
                double: false,
            })
        }
        "dblclick" | "doubleclick" => {
            if rest.is_empty() {
                bail!("usage: dblclick <@eN | selector | x,y>");
            }
            Ok(CtlCommand::Click {
                target: strip_quotes(rest),
                double: true,
            })
        }
        "hover" => {
            if rest.is_empty() {
                bail!("usage: hover <@eN | selector | x,y>");
            }
            Ok(CtlCommand::Hover {
                target: strip_quotes(rest),
            })
        }
        "fill" => {
            let (target, value) = split_first_token(rest);
            if target.is_empty() {
                bail!("usage: fill <@eN | selector> <value>");
            }
            Ok(CtlCommand::Fill {
                target: strip_quotes(target),
                value: strip_quotes(value.trim()),
            })
        }
        "type" => {
            if rest.is_empty() {
                bail!("usage: type <text>");
            }
            Ok(CtlCommand::Type {
                text: strip_quotes(rest),
            })
        }
        "select" => {
            let (target, value) = split_first_token(rest);
            if target.is_empty() || value.trim().is_empty() {
                bail!("usage: select <@eN | selector> <value>");
            }
            Ok(CtlCommand::Select {
                target: strip_quotes(target),
                value: strip_quotes(value.trim()),
            })
        }
        "upload" => {
            let (target, path) = split_first_token(rest);
            if target.is_empty() || path.trim().is_empty() {
                bail!("usage: upload <css-selector> <file-path>");
            }
            Ok(CtlCommand::Upload {
                target: strip_quotes(target),
                path: strip_quotes(path.trim()),
            })
        }
        "viewport" | "resize" => parse_viewport_cmd(rest),
        "record" => parse_record_cmd(rest),
        "key" | "press" => {
            if rest.is_empty() {
                bail!("usage: key <Enter|Tab|Escape|Backspace|ArrowDown|...>");
            }
            Ok(CtlCommand::Key {
                key: strip_quotes(rest),
            })
        }
        "shortcut" | "hotkey" => {
            if rest.is_empty() {
                bail!("usage: shortcut <Cmd+K | Ctrl+Shift+P | ⌘ K>");
            }
            let mut keys: Vec<String> = if rest.contains('+') {
                rest.split('+')
                    .map(|s| strip_quotes(s).trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            } else {
                rest.split_whitespace()
                    .map(strip_quotes)
                    .filter(|s| !s.is_empty())
                    .collect()
            };
            // The final plus in Cmd++ is the primary key.
            if rest == "+" || rest.ends_with("++") {
                keys.push("+".into());
            }
            if keys.is_empty() {
                bail!("usage: shortcut <Cmd+K | Ctrl+Shift+P>");
            }
            Ok(CtlCommand::Shortcut { keys })
        }
        "goto" | "open" | "navigate" => {
            if rest.is_empty() {
                bail!("usage: goto <url>");
            }
            let url = normalize_url(strip_quotes(rest));
            Ok(CtlCommand::Goto { url, fast: false })
        }
        "goto-now" | "goto-fast" => {
            if rest.is_empty() {
                bail!("usage: goto-now <url>");
            }
            let url = normalize_url(strip_quotes(rest));
            Ok(CtlCommand::Goto { url, fast: true })
        }
        "headers" => {
            if rest.is_empty() {
                bail!("usage: headers {{\"Header\":\"Value\"}}");
            }
            let headers: BTreeMap<String, String> = serde_json::from_str(rest)
                .map_err(|e| anyhow::anyhow!("invalid headers JSON: {e}"))?;
            Ok(CtlCommand::Headers { headers })
        }
        "init-script" => {
            if rest.is_empty() {
                bail!("usage: init-script <js>");
            }
            Ok(CtlCommand::InitScript {
                source: rest.to_string(),
            })
        }
        "clear-cookies" => Ok(CtlCommand::ClearCookies),
        "clear-origin" | "clear-site" => {
            let origin = if rest.is_empty() {
                None
            } else {
                Some(strip_quotes(rest))
            };
            Ok(CtlCommand::ClearOrigin { origin })
        }
        "gc" | "purge-memory" => Ok(CtlCommand::Gc),
        "scroll" => parse_scroll_cmd(rest),
        "wait" => {
            let (sub, val) = split_first_token(rest);
            match sub.to_ascii_lowercase().as_str() {
                "text" => {
                    if val.trim().is_empty() {
                        bail!("usage: wait text <substring> [timeout_ms]");
                    }
                    Ok(CtlCommand::WaitText {
                        text: strip_quotes(val.trim()),
                        timeout_ms: 5000,
                    })
                }
                "ms" => {
                    let ms = val.trim().parse::<u64>().unwrap_or(250).min(30_000);
                    Ok(CtlCommand::WaitMs { ms })
                }
                other => {
                    if let Ok(ms) = other.parse::<u64>() {
                        Ok(CtlCommand::WaitMs { ms: ms.min(30_000) })
                    } else if !rest.is_empty() {
                        Ok(CtlCommand::WaitText {
                            text: strip_quotes(rest),
                            timeout_ms: 5000,
                        })
                    } else {
                        bail!("usage: wait text <substring> | wait <ms>");
                    }
                }
            }
        }
        "back" => Ok(CtlCommand::Back),
        "forward" => Ok(CtlCommand::Forward),
        "reload" => Ok(CtlCommand::Reload),
        "focus" | "activate" => Ok(CtlCommand::Focus),
        "close" => Ok(CtlCommand::Close),
        "refresh" => Ok(CtlCommand::Refresh),
        other => bail!(
            "unknown ctl command '{other}' (supported: click, dblclick, hover, fill, type, select, upload, viewport, record, key, goto, scroll, wait, back, forward, reload, focus, close, refresh)"
        ),
    }
}

fn parse_viewport_cmd(rest: &str) -> Result<CtlCommand> {
    let tokens: Vec<&str> = rest.split_whitespace().collect();
    if tokens.is_empty() {
        bail!("usage: viewport <width> <height> [dpr] [mobile] | viewport <WxH[@Sx]> [mobile] | viewport reset");
    }
    if matches!(
        tokens[0].to_ascii_lowercase().as_str(),
        "reset" | "clear" | "default" | "auto"
    ) {
        return Ok(CtlCommand::ViewportReset);
    }

    let mut width: Option<u32> = None;
    let mut height: Option<u32> = None;
    let mut dpr: f64 = 1.0;
    let mut mobile = false;
    let mut idx = 0usize;

    // Support compact `1920x1080` or `1440x900@2x` as first token
    if tokens[0].contains('x') {
        let (wh, scale_opt) = match tokens[0].split_once('@') {
            Some((wh, sc)) => (wh, Some(sc.strip_suffix('x').unwrap_or(sc))),
            None => (tokens[0], None),
        };
        if let Some((w_s, h_s)) = wh.split_once('x')
            && let (Ok(w), Ok(h)) = (w_s.parse::<u32>(), h_s.parse::<u32>())
        {
            width = Some(w);
            height = Some(h);
            if let Some(sc_s) = scale_opt {
                dpr = sc_s
                    .parse::<f64>()
                    .map_err(|_| anyhow::anyhow!("invalid dpr '{sc_s}'"))?;
            }
            idx = 1;
        }
    }

    if width.is_none() {
        if tokens.len() < 2 {
            bail!("usage: viewport <width> <height> [dpr] [mobile]");
        }
        width = Some(
            tokens[0]
                .parse::<u32>()
                .map_err(|_| anyhow::anyhow!("invalid viewport width '{}'", tokens[0]))?,
        );
        height = Some(
            tokens[1]
                .parse::<u32>()
                .map_err(|_| anyhow::anyhow!("invalid viewport height '{}'", tokens[1]))?,
        );
        idx = 2;
    }

    for tok in &tokens[idx..] {
        let low = tok.to_ascii_lowercase();
        if low == "mobile" {
            mobile = true;
        } else if low == "desktop" {
            mobile = false;
        } else {
            let trimmed = low.trim_start_matches('@').trim_end_matches('x');
            if let Ok(val) = trimmed.parse::<f64>() {
                dpr = val;
            } else {
                bail!("unexpected viewport option '{tok}'");
            }
        }
    }

    let w = width.unwrap().clamp(64, 7680);
    let h = height.unwrap().clamp(64, 7680);
    let dpr = dpr.clamp(0.5, 4.0);
    Ok(CtlCommand::Viewport {
        width: w,
        height: h,
        dpr,
        mobile,
    })
}

fn parse_scroll_cmd(rest: &str) -> Result<CtlCommand> {
    let tokens: Vec<&str> = rest.split_whitespace().collect();
    let mut smooth = true;
    let mut direction = "down".to_string();
    let mut amount = 500.0f64;
    let mut duration_ms: Option<u64> = None;
    let mut amount_set = false;

    for tok in tokens {
        let low = tok.to_ascii_lowercase();
        match low.as_str() {
            "instant" | "jump" => smooth = false,
            "smooth" => smooth = true,
            "up" | "down" | "left" | "right" => direction = low,
            _ => {
                if let Some(ms_s) = low.strip_suffix("ms")
                    && let Ok(ms) = ms_s.parse::<u64>()
                {
                    duration_ms = Some(ms.clamp(50, 5000));
                } else if let Ok(v) = low.parse::<f64>() {
                    if !amount_set {
                        amount = v;
                        amount_set = true;
                    } else {
                        duration_ms = Some((v.round() as u64).clamp(50, 5000));
                    }
                }
            }
        }
    }
    Ok(CtlCommand::Scroll {
        direction,
        amount,
        smooth,
        duration_ms,
    })
}

fn parse_record_cmd(rest: &str) -> Result<CtlCommand> {
    let tokens: Vec<&str> = rest.split_whitespace().collect();
    if tokens.is_empty() {
        bail!(
            "usage: record start [fps] [WxH[@Sx]] [cursor] [skip-loading] [skip-idle[=450ms]] | record pause | record resume | record ff <Nx> | record normal | record stop"
        );
    }
    match tokens[0].to_ascii_lowercase().as_str() {
        "stop" | "finish" | "end" => Ok(CtlCommand::RecordStop),
        "pause" => Ok(CtlCommand::RecordPause),
        "resume" | "unpause" => Ok(CtlCommand::RecordResume),
        "normal" | "realtime" => Ok(CtlCommand::RecordSpeed {
            multiplier: 1,
            badge: None,
        }),
        "cue" => parse_record_cue(rest),
        "ff" | "fastforward" | "speed" => {
            let mult_tok = tokens.get(1).copied().unwrap_or("8");
            let low = mult_tok.to_ascii_lowercase();
            let clean = low.trim_end_matches('x');
            let multiplier = clean
                .parse::<u32>()
                .map_err(|_| anyhow::anyhow!("invalid fast-forward multiplier '{mult_tok}'"))?
                .clamp(1, 32);
            let badge = if multiplier > 1 {
                tokens
                    .get(2)
                    .map(|s| strip_quotes(s))
                    .or_else(|| Some(format!("{multiplier}×")))
            } else {
                None
            };
            Ok(CtlCommand::RecordSpeed { multiplier, badge })
        }
        "start" => {
            let mut fps: u32 = 60;
            let mut width: Option<u32> = None;
            let mut height: Option<u32> = None;
            let mut dpr: Option<f64> = None;
            let mut cursor = false;
            let mut skip_loading = false;
            let mut idle_cap_ms: Option<u64> = None;
            let mut plugin: Option<String> = None;
            let mut plugin_args: Vec<(String, String)> = Vec::new();

            for tok in &tokens[1..] {
                let low = tok.to_ascii_lowercase();
                let flag = low.trim_start_matches("--");
                if matches!(flag, "cursor" | "pointer" | "click-rings") {
                    cursor = true;
                } else if matches!(flag, "no-cursor") {
                    cursor = false;
                } else if matches!(flag, "skip-loading" | "skip_loading" | "no-loading") {
                    skip_loading = true;
                } else if matches!(flag, "skip-idle" | "skip_idle" | "trim-idle") {
                    idle_cap_ms = Some(450);
                } else if let Some(val) = flag
                    .strip_prefix("skip-idle=")
                    .or_else(|| flag.strip_prefix("skip_idle="))
                    .or_else(|| flag.strip_prefix("idle-cap="))
                    .or_else(|| flag.strip_prefix("idle_cap="))
                {
                    let ms_s = val.trim_end_matches("ms");
                    let ms = ms_s
                        .parse::<u64>()
                        .map_err(|_| anyhow::anyhow!("invalid idle cap '{tok}'"))?
                        .clamp(100, 10_000);
                    idle_cap_ms = Some(ms);
                } else if let Some(orig_val) = tok
                    .trim_start_matches("--")
                    .strip_prefix("plugin=")
                    .or_else(|| tok.trim_start_matches("--").strip_prefix("PLUGIN="))
                {
                    let p = strip_quotes(orig_val);
                    if !p.is_empty() {
                        plugin = Some(p);
                    }
                } else if let Some((k, v)) = tok.trim_start_matches("--").split_once('=') {
                    plugin_args.push((k.to_string(), strip_quotes(v)));
                } else if let Some(f_s) = flag.strip_suffix("fps") {
                    fps = f_s
                        .parse::<u32>()
                        .map_err(|_| anyhow::anyhow!("invalid fps '{tok}'"))?;
                } else if flag.contains('x') {
                    let (wh, sc_opt) = match flag.split_once('@') {
                        Some((wh, sc)) => (wh, Some(sc.strip_suffix('x').unwrap_or(sc))),
                        None => (flag, None),
                    };
                    let Some((w_s, h_s)) = wh.split_once('x') else {
                        bail!("invalid record resolution '{tok}'");
                    };
                    width = Some(
                        w_s.parse::<u32>()
                            .map_err(|_| anyhow::anyhow!("invalid width '{w_s}'"))?
                            .clamp(64, 3840),
                    );
                    height = Some(
                        h_s.parse::<u32>()
                            .map_err(|_| anyhow::anyhow!("invalid height '{h_s}'"))?
                            .clamp(64, 2160),
                    );
                    if let Some(sc_s) = sc_opt {
                        dpr = Some(
                            sc_s.parse::<f64>()
                                .map_err(|_| anyhow::anyhow!("invalid dpr '{sc_s}'"))?
                                .clamp(0.5, 4.0),
                        );
                    }
                } else if let Ok(f) = flag.parse::<u32>() {
                    fps = f;
                } else {
                    bail!("unexpected record option '{tok}'");
                }
            }
            Ok(CtlCommand::RecordStart {
                fps: fps.clamp(5, 60),
                width,
                height,
                dpr,
                cursor,
                skip_loading,
                idle_cap_ms,
                plugin,
                plugin_args,
            })
        }
        other => bail!(
            "unknown record action '{other}' (expected start, stop, pause, resume, ff, normal, or cue)"
        ),
    }
}

fn parse_record_cue(rest: &str) -> Result<CtlCommand> {
    // rest starts with "cue ..."
    let (_, after_cue) = split_first_token(rest);
    let (kind_raw, args_raw) = split_first_token(after_cue);
    let kind = kind_raw.trim().to_ascii_lowercase();
    if kind.is_empty() {
        bail!("usage: record cue <zoom <factor> [@eN|x,y] | speak \"text\" | chapter \"title\" | custom ...>");
    }
    let args = args_raw.trim();
    if kind == "zoom" {
        let (z_tok, tgt_raw) = split_first_token(args);
        let z_clean = z_tok.trim_end_matches('x');
        let zoom = z_clean
            .parse::<f64>()
            .map_err(|_| anyhow::anyhow!("invalid zoom factor '{z_tok}'"))?
            .clamp(1.0, 3.0);
        let target = if tgt_raw.trim().is_empty() {
            None
        } else {
            Some(strip_quotes(tgt_raw.trim()))
        };
        Ok(CtlCommand::RecordCue {
            kind,
            value: None,
            target,
            zoom: Some(zoom),
        })
    } else {
        let value = if args.is_empty() {
            None
        } else {
            Some(strip_quotes(args))
        };
        Ok(CtlCommand::RecordCue {
            kind,
            value,
            target: None,
            zoom: None,
        })
    }
}

fn split_first_token(s: &str) -> (&str, &str) {
    let s = s.trim_start();
    if s.is_empty() {
        return ("", "");
    }
    if let Some(quote) = s.chars().next().filter(|&c| c == '"' || c == '\'') {
        let mut escaped = false;
        for (idx, ch) in s[1..].char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
                continue;
            }
            if ch == quote {
                let end = idx + 2;
                return (&s[..end], &s[end..]);
            }
        }
    }
    match s.find(char::is_whitespace) {
        Some(idx) => (&s[..idx], &s[idx..]),
        None => (s, ""),
    }
}

fn strip_quotes(s: &str) -> String {
    let s = s.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

pub fn normalize_url(raw: String) -> String {
    let t = raw.trim();
    if t.contains("://") || t.starts_with("about:") || t.starts_with("data:") || t.starts_with("file:") {
        t.to_string()
    } else {
        format!("https://{t}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_common_commands() {
        assert_eq!(
            parse_ctl_command("click @e2").unwrap(),
            CtlCommand::Click {
                target: "@e2".into(),
                double: false
            }
        );
        assert_eq!(
            parse_ctl_command("fill @e2 hello@test.com").unwrap(),
            CtlCommand::Fill {
                target: "@e2".into(),
                value: "hello@test.com".into()
            }
        );
        assert_eq!(
            parse_ctl_command("fill @e2 \"hello world\"").unwrap(),
            CtlCommand::Fill {
                target: "@e2".into(),
                value: "hello world".into()
            }
        );
        assert_eq!(
            parse_ctl_command("goto localhost:3000").unwrap(),
            CtlCommand::Goto {
                url: "https://localhost:3000".into(),
                fast: false,
            }
        );
        assert_eq!(
            parse_ctl_command("scroll down 600").unwrap(),
            CtlCommand::Scroll {
                direction: "down".into(),
                amount: 600.0,
                smooth: true,
                duration_ms: None,
            }
        );
        assert_eq!(
            parse_ctl_command("scroll instant up 400").unwrap(),
            CtlCommand::Scroll {
                direction: "up".into(),
                amount: 400.0,
                smooth: false,
                duration_ms: None,
            }
        );
        assert_eq!(
            parse_ctl_command("scroll down 800 500ms").unwrap(),
            CtlCommand::Scroll {
                direction: "down".into(),
                amount: 800.0,
                smooth: true,
                duration_ms: Some(500),
            }
        );
        assert_eq!(
            parse_ctl_command("wait text Dashboard").unwrap(),
            CtlCommand::WaitText {
                text: "Dashboard".into(),
                timeout_ms: 5000
            }
        );
        assert_eq!(
            parse_ctl_command("upload \"#file-input\" \"/tmp/my paper.pdf\"").unwrap(),
            CtlCommand::Upload {
                target: "#file-input".into(),
                path: "/tmp/my paper.pdf".into()
            }
        );
        assert_eq!(
            parse_ctl_command("viewport 1920 1080 2").unwrap(),
            CtlCommand::Viewport {
                width: 1920,
                height: 1080,
                dpr: 2.0,
                mobile: false
            }
        );
        assert_eq!(
            parse_ctl_command("viewport 390x844@3x mobile").unwrap(),
            CtlCommand::Viewport {
                width: 390,
                height: 844,
                dpr: 3.0,
                mobile: true
            }
        );
        assert_eq!(
            parse_ctl_command("viewport reset").unwrap(),
            CtlCommand::ViewportReset
        );
        assert_eq!(
            parse_ctl_command(
                "record start 30 1280x720@2x cursor skip-loading skip-idle=300ms plugin=studio pad=56"
            )
            .unwrap(),
            CtlCommand::RecordStart {
                fps: 30,
                width: Some(1280),
                height: Some(720),
                dpr: Some(2.0),
                cursor: true,
                skip_loading: true,
                idle_cap_ms: Some(300),
                plugin: Some("studio".into()),
                plugin_args: vec![("pad".into(), "56".into())],
            }
        );
        assert_eq!(
            parse_ctl_command("record cue zoom 1.4 @e5").unwrap(),
            CtlCommand::RecordCue {
                kind: "zoom".into(),
                value: None,
                target: Some("@e5".into()),
                zoom: Some(1.4),
            }
        );
        assert_eq!(
            parse_ctl_command("record cue speak \"Click Pricing to compare plans.\"").unwrap(),
            CtlCommand::RecordCue {
                kind: "speak".into(),
                value: Some("Click Pricing to compare plans.".into()),
                target: None,
                zoom: None,
            }
        );
        assert_eq!(
            parse_ctl_command("shortcut Cmd+K").unwrap(),
            CtlCommand::Shortcut {
                keys: vec!["Cmd".into(), "K".into()],
            }
        );
        assert_eq!(
            parse_ctl_command("record pause").unwrap(),
            CtlCommand::RecordPause
        );
        assert_eq!(
            parse_ctl_command("record resume").unwrap(),
            CtlCommand::RecordResume
        );
        assert_eq!(
            parse_ctl_command("record ff 8x").unwrap(),
            CtlCommand::RecordSpeed {
                multiplier: 8,
                badge: Some("8×".into()),
            }
        );
        assert_eq!(
            parse_ctl_command("record normal").unwrap(),
            CtlCommand::RecordSpeed {
                multiplier: 1,
                badge: None,
            }
        );
        assert_eq!(
            parse_ctl_command("record stop").unwrap(),
            CtlCommand::RecordStop
        );
        assert_eq!(
            parse_ctl_command("clear-origin").unwrap(),
            CtlCommand::ClearOrigin { origin: None }
        );
        assert_eq!(
            parse_ctl_command("clear-origin http://t1.localhost:3000").unwrap(),
            CtlCommand::ClearOrigin {
                origin: Some("http://t1.localhost:3000".into()),
            }
        );
        assert_eq!(
            parse_ctl_command("goto-now https://example.com").unwrap(),
            CtlCommand::Goto {
                url: "https://example.com".into(),
                fast: true,
            }
        );
        assert_eq!(parse_ctl_command("gc").unwrap(), CtlCommand::Gc);
    }
}
