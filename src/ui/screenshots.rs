//! Export real Ratatui cells using only the synthetic snapshot fixture.
use super::{
    app::{App, Page},
    snapshots::seeded_app,
    view,
};
use crate::diagnostic::Diagnostic;
use ratatui::{
    Terminal,
    backend::TestBackend,
    buffer::CellWidth,
    style::{Color, Modifier},
};
use std::{fs, path::Path};

fn color(value: Color) -> String {
    if let Color::Rgb(r, g, b) = value {
        format!("#{r:02x}{g:02x}{b:02x}")
    } else {
        format!("{value:?}")
    }
}

fn capture(app: &mut App, name: &str) {
    let (width, height) = (108, 29);
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| view::draw(frame, app)).unwrap();
    let buffer = terminal.backend().buffer();
    let mut cells = Vec::new();
    for y in 0..height {
        let mut x = 0;
        while x < width {
            let cell = &buffer[(x, y)];
            let span = cell.symbol().cell_width().max(1);
            cells.push((
                x,
                y,
                span,
                cell.symbol(),
                color(cell.fg),
                color(cell.bg),
                cell.modifier.contains(Modifier::BOLD),
            ));
            x += span;
        }
    }
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/ux/screens");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join(format!("{name}.json")),
        serde_json::to_vec(&(width, height, cells)).unwrap(),
    )
    .unwrap();
}

#[test]
fn export_readme_frames() {
    if std::env::var("BOXTUI_SCREENSHOTS").as_deref() != Ok("1") {
        return;
    }
    let mut app = seeded_app();
    app.flow.shell_env = Some("Unset");
    // Show the managed selector and its nested URLTest group in both views.
    let mut groups = std::mem::take(&mut app.runtime.groups);
    let auto = crate::clash_api::Node {
        name: groups[1].name.clone(),
        kind: groups[1].kind.clone(),
        delay: None,
    };
    groups[0].name = "proxy".into();
    groups[0].current = auto.name.clone();
    groups[0].nodes.insert(0, auto);
    app.runtime_event(crate::clash_api::Event::Groups(groups));
    // Fill the visible traffic history with synthetic samples.
    for (up, down) in [
        (21, 65),
        (11, 39),
        (6, 16),
        (18, 38),
        (23, 47),
        (55, 72),
        (59, 62),
        (45, 74),
        (33, 66),
        (28, 52),
        (23, 34),
        (15, 26),
        (9, 9),
        (22, 15),
        (13, 11),
        (10, 7),
        (12, 34),
        (9, 77),
        (15, 64),
        (24, 47),
        (26, 45),
        (38, 50),
        (55, 59),
        (60, 71),
        (54, 80),
        (43, 70),
        (32, 73),
        (25, 62),
        (22, 37),
        (15, 32),
        (15, 40),
        (24, 26),
        (30, 15),
        (24, 11),
        (28, 22),
        (20, 23),
        (18, 28),
    ] {
        app.runtime_event(crate::clash_api::Event::Traffic(
            crate::clash_api::Traffic {
                up: up * 2048,
                down: down * 16_384,
            },
        ));
    }
    app.management.snapshot.kernel_available = true;
    app.management.snapshot.quick_target = "日常 Daily".into();
    app.management.snapshot.release = None;
    capture(&mut app, "dashboard");
    app.page = Page::Proxies;
    capture(&mut app, "proxies");
    app.page = Page::Dashboard;
    app.quick_import();
    app.paste("https://example.test/subscription");
    capture(&mut app, "quick-import");
    app.key(crossterm::event::KeyCode::Esc.into());
    app.report_failure(Diagnostic::new(
        "Apply profile", "Validate",
        "sing-box check failed (exit status: 1)\nFATAL route.rules[3].outbound: outbound tag not found",
    ));
    capture(&mut app, "diagnostics");
}
