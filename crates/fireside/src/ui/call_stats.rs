//! Call stats: live numbers for the voice connection, opened from the info button in the voice
//! panel.

use fireside_core::VoiceStats;
use fireside_proto::VoiceCodec;
use rune::{Color, El, LineCap, ScrollSpec, Shape, Tx, col, el, row, spacer, text};

use super::widgets::{Kind, button, icon_button};
use crate::icons;
use crate::state::{STATS_HISTORY, State, StatsSample, TRANSPORT_STATS};
use crate::theme::{self, Palette};

const PAD: f32 = 32.0;
const GAP: f32 = 12.0;
const TILE_GRAPH_H: f32 = 36.0;
const GRAPH_H: f32 = 72.0;

pub fn page(s: &State, window_width: f32, p: &Palette) -> El {
    // The page spans the window minus the server rail.
    let content_w = (window_width - 72.0 - 2.0 * PAD).max(480.0);
    let stats = &s.call_stats;
    let server = stats.latest.as_ref().and_then(|st| s.servers.iter().find(|sv| sv.bookmark.id == st.server));
    let subtitle = match (server, stats.latest.as_ref()) {
        (Some(sv), Some(_)) => {
            let channel = sv.my_voice_channel().and_then(|id| sv.channel(id)).map_or("voice", |c| c.name.as_str());
            format!("{channel} on {} · live", sv.bookmark.name)
        }
        _ if !stats.heard => "Connecting…".to_owned(),
        _ => "Not in a voice channel".to_owned(),
    };
    let header = row()
        .w_full()
        .gap(12.0)
        .center_y()
        .child(
            col()
                .grow(1.0)
                .shrink()
                .gap(2.0)
                .child(text("Call stats").font(theme::HERO).color(p.text))
                .child(text(subtitle).font(theme::LABEL).color(p.muted)),
        )
        .child(
            button("stats/copy", "Copy stats", Kind::Secondary, p)
                .on_press(|s: &mut State, tx: &mut Tx| tx.copy(s.call_stats_report())),
        )
        .child(icon_button("stats/close", &icons::CLOSE, "Close", p.muted, p).on_press(
            |s: &mut State, tx: &mut Tx| {
                tx.instant();
                s.close_settings()
            },
        ));

    let mut body = col().w_full().gap(16.0).child(header);
    match &stats.latest {
        Some(st) => {
            let now = stats.current();
            body = body
                .child(tiles(&stats.history, now, content_w, p))
                .child(connection(s, st, p))
                .child(network(&stats.history, st, now, content_w, p))
                .child(failures(st, p));
        }
        None => {
            body = body.child(
                card("Nothing to show", p).child(
                    text(if stats.heard {
                        "Join a voice channel and its connection numbers show up here."
                    } else {
                        "Waiting for the first numbers…"
                    })
                    .font(theme::BODY)
                    .color(p.muted),
                ),
            );
        }
    }
    col()
        .key("call-stats")
        .w_full()
        .h_full()
        .fill(p.bg)
        .scroll(ScrollSpec::default())
        .child(col().w_full().padding(PAD).child(body))
}

// ---------------------------------------------------------------------------------------------
// Sections

fn tiles(history: &std::collections::VecDeque<StatsSample>, now: StatsSample, content_w: f32, p: &Palette) -> El {
    // Without the connection's numbers (in the browser) there's no ping tile.
    let count = if TRANSPORT_STATS { 4.0 } else { 3.0 };
    let w = (content_w - (count - 1.0) * GAP) / count;
    let series = |f: fn(&StatsSample) -> f32| history.iter().map(f).collect::<Vec<f32>>();
    let tile = |label: &str, value: String, values: Vec<f32>, color: Color| {
        col()
            .w(w)
            .gap(4.0)
            .padding(12.0)
            .radius(10.0)
            .fill(p.surface)
            .child(text(label.to_owned()).font(theme::LABEL).color(p.muted))
            .child(text(value).font(theme::TITLE).color(p.text))
            .child(el().size(w - 24.0, TILE_GRAPH_H).shape(sparkline(&values, w - 24.0, TILE_GRAPH_H, None, color)))
    };
    let loss = now.out_loss.max(now.in_loss);
    let mut tiles = row().w_full().gap(GAP);
    if TRANSPORT_STATS {
        tiles = tiles.child(tile("Ping", format!("{:.0} ms", now.rtt_ms), series(|x| x.rtt_ms), p.live));
    }
    tiles
        .child(tile("Out", bitrate(now.out_bps), series(|x| x.out_bps), p.accent))
        .child(tile("In", bitrate(now.in_bps), series(|x| x.in_bps), p.warn))
        .child(tile(
            "Loss",
            percent(loss),
            series(|x| x.out_loss.max(x.in_loss)),
            if loss > 2.0 { p.danger } else { p.muted },
        ))
}

fn connection(s: &State, st: &VoiceStats, p: &Palette) -> El {
    let server = s.servers.iter().find(|sv| sv.bookmark.id == st.server);
    let codec = match st.codec.codec {
        VoiceCodec::OpusVoice => "Opus (voice)",
        VoiceCodec::OpusMusic => "Opus (music)",
    };
    let layout = if st.codec.codec.channels() == 2 { "stereo" } else { "mono" };
    let codec = format!("{codec}, {layout}, {} ms frames", st.codec.frame_ms());
    let fingerprint = server
        .and_then(|sv| sv.bookmark.fingerprint.as_deref())
        .map_or("Not pinned".to_owned(), |f| format!("Pinned {}…", &f[..f.len().min(16)]));
    let mut rows = vec![("Server", server.map_or("?".into(), |sv| sv.bookmark.address.clone()))];
    // The browser doesn't say.
    if let Some(remote) = st.remote {
        rows.push(("Remote address", remote.to_string()));
    }
    // Not every platform can tell which local address a connection uses.
    if let Some(ip) = st.local_ip {
        rows.push(("Local IP", ip.to_string()));
    }
    rows.extend([
        ("Protocol", if cfg!(target_arch = "wasm32") { "WebTransport over HTTP/3" } else { "QUIC over UDP" }.into()),
        ("Encryption", "TLS 1.3".into()),
        ("Certificate", fingerprint),
        ("Audio codec", codec),
        ("Channel bitrate", bitrate(st.codec.bitrate as f32)),
        ("Microphone", if st.transmit { "Can transmit".into() } else { "Muted".into() }),
    ]);
    if TRANSPORT_STATS {
        rows.push(("Path MTU", format!("{} bytes", st.mtu)));
    }
    card("Connection", p).child(pairs(rows, p))
}

fn network(
    history: &std::collections::VecDeque<StatsSample>,
    st: &VoiceStats,
    now: StatsSample,
    content_w: f32,
    p: &Palette,
) -> El {
    // Inside the card's padding, three graphs side by side (two without ping, in the browser).
    let count = if TRANSPORT_STATS { 3.0 } else { 2.0 };
    let w = (content_w - 2.0 * 20.0 - (count - 1.0) * GAP) / count;
    let series = |f: fn(&StatsSample) -> f32| history.iter().map(f).collect::<Vec<f32>>();
    let throughput_max = history.iter().map(|x| x.out_bps.max(x.in_bps)).fold(1.0, f32::max);
    let throughput = sparkline(&series(|x| x.out_bps), w, GRAPH_H, Some(throughput_max), p.accent).stroke(
        points(&series(|x| x.in_bps), w, GRAPH_H, throughput_max),
        2.0,
        p.warn,
    );
    let graph = |title: &str, value: String, shape: Shape, legend: Option<El>| {
        let mut head = row()
            .w_full()
            .child(text(title.to_owned()).font(theme::LABEL).color(p.muted))
            .child(spacer())
            .child(text(value).font(theme::LABEL).color(p.text));
        if let Some(legend) = legend {
            head = head.child(legend);
        }
        col()
            .w(w)
            .gap(6.0)
            .child(head)
            .child(el().size(w, GRAPH_H).radius(6.0).fill(p.chrome).clip_rounded(6.0).shape(shape))
    };
    let legend = |color: Color, label: &str| {
        row()
            .gap(4.0)
            .center_y()
            .child(el().size(8.0, 8.0).radius(2.0).fill(color))
            .child(text(label.to_owned()).font(theme::LABEL).color(p.muted))
    };
    let mut graphs = row().w_full().gap(GAP);
    if TRANSPORT_STATS {
        graphs = graphs.child(graph(
            "Ping",
            format!("{:.0} ms", now.rtt_ms),
            sparkline(&series(|x| x.rtt_ms), w, GRAPH_H, None, p.live),
            None,
        ));
    }
    let graphs = graphs
        .child(graph(
            "Throughput",
            String::new(),
            throughput,
            Some(row().gap(10.0).child(legend(p.accent, "Out")).child(legend(p.warn, "In"))),
        ))
        .child(graph(
            "Loss",
            percent(now.out_loss.max(now.in_loss)),
            sparkline(&series(|x| x.out_loss), w, GRAPH_H, Some(10.0), p.danger).stroke(
                points(&series(|x| x.in_loss), w, GRAPH_H, 10.0),
                2.0,
                p.warn,
            ),
            None,
        ));
    let window = format!("Graphs show the last {STATS_HISTORY} seconds.");
    let mut rows = Vec::new();
    if TRANSPORT_STATS {
        rows.extend([
            ("Ping", format!("{:.0} ms", now.rtt_ms)),
            ("Lowest ping", format!("{:.0} ms", st.min_rtt.as_secs_f32() * 1000.0)),
            ("Bitrate out", bitrate(now.out_bps)),
            ("Bitrate in", bitrate(now.in_bps)),
        ]);
    } else {
        // In the browser the bitrates count voice alone (see `CallStats::push`).
        rows.extend([("Voice bitrate out", bitrate(now.out_bps)), ("Voice bitrate in", bitrate(now.in_bps))]);
    }
    rows.extend([
        ("Voice packets out /s", format!("{:.1}", now.out_pps)),
        ("Voice packets in /s", format!("{:.1}", now.in_pps)),
        ("Voice packets sent", st.voice_sent.packets.to_string()),
        ("Voice packets received", st.voice_received.packets.to_string()),
        ("Voice data sent", bytes(st.voice_sent.bytes)),
        ("Voice data received", bytes(st.voice_received.bytes)),
    ]);
    if TRANSPORT_STATS {
        rows.extend([
            ("Total data sent", bytes(st.udp_sent.bytes)),
            ("Total data received", bytes(st.udp_received.bytes)),
            ("Outbound loss", percent(now.out_loss)),
        ]);
    }
    rows.push(("Inbound loss", percent(now.in_loss)));
    card("Network", p).child(graphs).child(text(window).font(theme::LABEL).color(p.faint)).child(pairs(rows, p))
}

fn failures(st: &VoiceStats, p: &Palette) -> El {
    let mut rows =
        vec![("Voice frames missing", st.voice_lost.to_string()), ("Send errors", st.send_errors.to_string())];
    if TRANSPORT_STATS {
        rows.extend([
            ("QUIC packets lost", format!("{} of {}", st.quic_lost, st.quic_sent)),
            ("Congestion window", bytes(st.congestion_window)),
        ]);
    }
    card("Failures", p).child(pairs(rows, p))
}

// ---------------------------------------------------------------------------------------------
// Pieces

fn card(title: &str, p: &Palette) -> El {
    col()
        .w_full()
        .gap(12.0)
        .padding(20.0)
        .radius(12.0)
        .fill(p.surface)
        .child(row().gap(8.0).center_y().child(text(title.to_owned()).font(theme::HEADING).color(p.text)))
}

/// Label/value pairs in two columns, separated by hairlines.
fn pairs(items: Vec<(&str, String)>, p: &Palette) -> El {
    let cell = |(label, value): (&str, String)| {
        row()
            .w(0.0)
            .grow(1.0)
            .shrink()
            .py(8.0)
            .gap(12.0)
            .center_y()
            .child(text(label.to_owned()).font(theme::BODY).color(p.text))
            .child(spacer())
            .child(text(value).font(theme::BODY).color(p.muted).truncate_fade())
    };
    let mut c = col().w_full();
    let mut items = items.into_iter();
    while let Some(left) = items.next() {
        let mut line = row().w_full().gap(32.0).child(cell(left));
        line = match items.next() {
            Some(right) => line.child(cell(right)),
            None => line.child(el().w(0.0).grow(1.0)),
        };
        c = c.child(line).child(el().w_full().h(1.0).fill(p.separator));
    }
    c
}

/// The polyline for `values`, newest at the right edge, scaled to `max`.
fn points(values: &[f32], w: f32, h: f32, max: f32) -> Vec<[f32; 2]> {
    if values.len() < 2 {
        return Vec::new();
    }
    let dx = w / (STATS_HISTORY - 1) as f32;
    let start = w - dx * (values.len() - 1) as f32;
    let top = 4.0;
    values.iter().enumerate().map(|(i, v)| [start + dx * i as f32, h - (v / max).clamp(0.0, 1.0) * (h - top)]).collect()
}

/// A line graph scaled to `max`, or to its own peak (with headroom) when `None`.
fn sparkline(values: &[f32], w: f32, h: f32, max: Option<f32>, color: Color) -> Shape {
    let max = max.unwrap_or_else(|| values.iter().copied().fold(0.0, f32::max) * 1.25).max(1.0);
    let line = points(values, w, h, max);
    let shape = Shape::new().line([0.0, h - 0.5], [w, h - 0.5], 1.0, LineCap::Butt, color.alpha(0.25));
    if line.is_empty() { shape } else { shape.stroke(line, 2.0, color) }
}

fn bitrate(bps: f32) -> String {
    if bps >= 1_000_000.0 {
        format!("{:.1} Mbps", bps / 1_000_000.0)
    } else if bps >= 1_000.0 {
        format!("{:.1} kbps", bps / 1_000.0)
    } else {
        format!("{bps:.0} bps")
    }
}

fn bytes(n: u64) -> String {
    let n = n as f64;
    if n >= 1024.0 * 1024.0 * 1024.0 {
        format!("{:.2} GB", n / (1024.0 * 1024.0 * 1024.0))
    } else if n >= 1024.0 * 1024.0 {
        format!("{:.1} MB", n / (1024.0 * 1024.0))
    } else if n >= 1024.0 {
        format!("{:.1} KB", n / 1024.0)
    } else {
        format!("{n:.0} B")
    }
}

fn percent(x: f32) -> String {
    if x > 0.0 && x < 0.1 { "<0.1%".into() } else { format!("{x:.1}%") }
}
