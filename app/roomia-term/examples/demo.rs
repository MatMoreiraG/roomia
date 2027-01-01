//! Standalone host for the terminal element.
//!
//! `--cmd "LINE"` runs LINE in the first pane through `/bin/sh -c`, with the shell kept as
//! session leader so `roomia lead` passes its user-terminal check (see
//! `Program::shell_script`). Other panes run `$SHELL`. The app quits when every pane's program
//! has exited, and prints `PANE<i>_EXIT=code N` for each.

use gpui::{
    Bounds, Context, Entity, Focusable, Subscription, Window, WindowBounds, WindowOptions, div,
    prelude::*, px, rgb, size,
};
use roomia_term::{
    Exit, Program, SpawnOptions,
    element::{DEFAULT_FAMILY, TerminalConfig, TerminalEvent, TerminalView, terminal_font},
};
use std::time::Duration;

const USAGE: &str = "usage: demo [--cmd COMMAND] [--terms N] [--font FAMILY] [--exit-after-ms MS]";

struct Args {
    cmd: Option<String>,
    terms: usize,
    family: String,
    exit_after: Option<Duration>,
}

fn parse_args() -> Result<Args, String> {
    let mut args = std::env::args().skip(1);
    let mut parsed = Args {
        cmd: None,
        terms: 1,
        family: DEFAULT_FAMILY.to_owned(),
        exit_after: None,
    };
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--cmd" => parsed.cmd = Some(value()?),
            "--font" => parsed.family = value()?,
            "--terms" => {
                parsed.terms = value()?
                    .parse()
                    .ok()
                    .filter(|&n| n > 0)
                    .ok_or("--terms needs a positive count")?
            }
            "--exit-after-ms" => {
                let ms = value()?.parse().map_err(|_| "--exit-after-ms needs ms")?;
                parsed.exit_after = Some(Duration::from_millis(ms));
            }
            _ => return Err(format!("unknown argument {flag}")),
        }
    }
    Ok(parsed)
}

struct Demo {
    panes: Vec<Entity<TerminalView>>,
    exits: Vec<Option<Exit>>,
    _subscriptions: Vec<Subscription>,
}

impl Demo {
    fn new(panes: Vec<Entity<TerminalView>>, cx: &mut Context<Self>) -> Self {
        let subscriptions = panes
            .iter()
            .enumerate()
            .map(|(i, pane)| {
                cx.subscribe(
                    pane,
                    move |this: &mut Demo, _, event: &TerminalEvent, cx| {
                        if let TerminalEvent::Exited(exit) = event {
                            eprintln!("PANE{i}_EXIT={exit}");
                            this.exits[i] = Some(exit.clone());
                            if this.exits.iter().all(Option::is_some) {
                                cx.quit();
                            }
                        }
                    },
                )
            })
            .collect();
        Self {
            exits: vec![None; panes.len()],
            panes,
            _subscriptions: subscriptions,
        }
    }
}

impl Render for Demo {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let columns = (self.panes.len() as f64).sqrt().ceil() as usize;
        let mut root = div().size_full().flex().flex_col().bg(rgb(0x333333));
        for chunk in self.panes.chunks(columns) {
            let mut row = div().flex().flex_row().flex_1().overflow_hidden();
            for pane in chunk {
                row = row.child(
                    div()
                        .flex_1()
                        .h_full()
                        .overflow_hidden()
                        .border_1()
                        .border_color(rgb(0x333333))
                        .child(pane.clone()),
                );
            }
            root = root.child(row);
        }
        root
    }
}

fn main() {
    let args = match parse_args() {
        Ok(args) => args,
        Err(err) => {
            eprintln!("{err}\n{USAGE}");
            std::process::exit(2);
        }
    };
    gpui_platform::application().run(move |cx| {
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit()
            }
        })
        .detach();
        let bounds = Bounds::centered(None, size(px(960.), px(600.)), cx);
        let window = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            move |window, cx| {
                let config = TerminalConfig::new(terminal_font(&args.family, cx));
                let panes: Vec<_> = (0..args.terms)
                    .map(|i| {
                        let program = match &args.cmd {
                            Some(line) if i == 0 => Program::Command(line.clone()),
                            _ => Program::Shell,
                        };
                        TerminalView::spawn(&program, SpawnOptions::default(), config.clone(), cx)
                            .unwrap_or_else(|err| {
                                eprintln!("could not start pane {i}: {err}");
                                std::process::exit(1)
                            })
                    })
                    .collect();
                let first = panes[0].read(cx).focus_handle(cx);
                first.focus(window, cx);
                let exit_after = args.exit_after;
                cx.new(|cx| {
                    if let Some(delay) = exit_after {
                        cx.spawn(async move |_, cx| {
                            cx.background_executor().timer(delay).await;
                            cx.update(|cx| cx.quit());
                        })
                        .detach();
                    }
                    Demo::new(panes, cx)
                })
            },
        );
        cx.spawn(async move |cx| {
            window.await.expect("open window");
            cx.update(|cx| cx.activate(true));
        })
        .detach();
    });
}
