//! roomia-app: one window with the rooms sidebar and the selected room's view.
//!
//! Reads go through roomia-core in process, on background threads, in read-only mode. The app
//! writes settings and room files, and only through roomia-core functions that check the new
//! content before writing and refuse to overwrite an edit made on disk since the read:
//! `roomia_core::settings` for settings.json and the theme file, and
//! `roomia_core::profile::custom` (`set_one`, `reset_one`, `reset`, `link`, `apply`) and
//! `profile::save_as` for a room's room.toml and routing.toml and a new profile, each change
//! logged in the room's `profile-changes.jsonl` as `user (app)`. It never writes the registry or
//! job files. Its own state is one file, the room remembered for `startup.room = "last"`. The
//! processes it starts are a room's leader, `roomia --room ROOM lead ACCOUNT` in a terminal, when
//! the user clicks Start, and the roomia commands behind Refresh and Cancel.

mod state;
mod theme;
mod views;
mod watch;

use std::{path::PathBuf, process::ExitCode, time::Duration};

use gpui::{
    AppContext, Bounds, SharedString, TitlebarOptions, WindowBounds, WindowOptions, px, size,
};

use state::settings::SettingsSource;
use theme::{Loaded, Theme, ThemeSource};

const USAGE: &str = "usage: roomia-app [--room DIR] [--theme FILE] [--roomia FILE] [--exit-after-ms MS]
       roomia-app --print-theme
       roomia-app --list-rooms [--all]

  --room DIR         select this room at start (its project folder or room folder)
  --theme FILE       theme file to use and watch (default: theme.toml in the roomia config folder)
  --roomia FILE      roomia binary for leader starts and quota refresh (default: beside the app, then PATH)
  --exit-after-ms MS quit after MS milliseconds (for start-up checks)
  --print-theme      print the default (V5) theme file and exit
  --list-rooms       print the sidebar's rooms and how long reading them took, then exit
  --all              with --list-rooms, include temporary and missing rooms";

struct Args {
    room: Option<PathBuf>,
    theme: Option<PathBuf>,
    roomia: Option<PathBuf>,
    exit_after: Option<Duration>,
    print_theme: bool,
    list_rooms: bool,
    all: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut args = std::env::args().skip(1);
    let mut parsed = Args {
        room: None,
        theme: None,
        roomia: None,
        exit_after: None,
        print_theme: false,
        list_rooms: false,
        all: false,
    };
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--room" => parsed.room = Some(value()?.into()),
            "--theme" => parsed.theme = Some(value()?.into()),
            "--roomia" => parsed.roomia = Some(value()?.into()),
            "--exit-after-ms" => {
                let ms = value()?
                    .parse()
                    .map_err(|_| "--exit-after-ms needs a number of milliseconds")?;
                parsed.exit_after = Some(Duration::from_millis(ms));
            }
            "--print-theme" => parsed.print_theme = true,
            "--list-rooms" => parsed.list_rooms = true,
            "--all" => parsed.all = true,
            "-h" | "--help" => return Err(String::new()),
            _ => return Err(format!("unknown argument {flag}")),
        }
    }
    Ok(parsed)
}

fn list_rooms(all: bool) -> ExitCode {
    let (entries, took) = state::read::rooms(all);
    let entries = match entries {
        Ok(entries) => entries,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    let list = state::rooms::RoomList::build(&entries, all);
    println!(
        "{} registry entries read in {} ms: {} with a folder, {} missing, {}",
        entries.len(),
        took.as_millis(),
        list.present,
        list.missing,
        list.summary()
    );
    for row in &list.rows {
        let state = if !row.exists {
            "missing".to_owned()
        } else if row.running {
            format!("running, {} working", row.working)
        } else {
            "stopped".to_owned()
        };
        println!("{}\t{}\t{}", row.name, state, row.path.display());
    }
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(args) => args,
        Err(error) => {
            if error.is_empty() {
                println!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            eprintln!("{error}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    if args.print_theme {
        print!("{}", Theme::default().to_toml());
        return ExitCode::SUCCESS;
    }
    if args.list_rooms {
        return list_rooms(args.all);
    }

    // The first theme read happens here so the window opens with it; later changes come from
    // the background watcher.
    let mut source = ThemeSource::new(args.theme.clone().or_else(theme::default_path));
    let first = source.poll();
    let (theme, from_file, problem) = match first {
        Some(Loaded::File(theme)) => (*theme, true, None),
        Some(Loaded::Error(error)) => (Theme::default(), false, Some(error)),
        _ => (Theme::default(), false, None),
    };
    if let Some(problem) = &problem {
        eprintln!("theme: {problem}; using the default theme");
    }
    let mut settings_source = SettingsSource::new(roomia_core::settings::path());
    let settings = settings_source
        .poll()
        .unwrap_or_else(|| Err("HOME or XDG_CONFIG_HOME is required to find settings.json".into()));
    if let Err(problem) = &settings {
        eprintln!("settings: {problem}; using the default settings");
    }
    let options = views::Options {
        theme_path: source.path().filter(|_| from_file).map(ToOwned::to_owned),
        room: args.room,
        exit_after: args.exit_after,
        theme_problem: problem,
        roomia: args.roomia,
        settings,
    };

    gpui_platform::application().run(move |cx| {
        // The app ends with its main window; the Settings window may still be open then.
        let main_window = std::rc::Rc::new(std::cell::Cell::new(None));
        let closed_main = main_window.clone();
        cx.on_window_closed(move |cx, id| {
            if closed_main.get() == Some(id) || cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        let s = &theme.sizes;
        let bounds = Bounds::centered(None, size(px(s.window_width), px(s.window_height)), cx);
        let min = size(px(s.min_window_width), px(s.min_window_height));
        let window = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(min),
                titlebar: Some(TitlebarOptions {
                    title: Some(SharedString::from("roomia")),
                    ..Default::default()
                }),
                app_id: Some("roomia".into()),
                ..Default::default()
            },
            move |window, cx| {
                let app = cx.new(|cx| {
                    views::RoomiaApp::new(theme, source, settings_source, options, window, cx)
                });
                // Closing with running jobs or leaders asks first (see `views::close_jobs` and
                // `views::terminal`).
                let weak = app.downgrade();
                window.on_window_should_close(cx, move |window, cx| {
                    weak.update(cx, |app, cx| app.should_close(window, cx))
                        .unwrap_or(true)
                });
                app
            },
        );
        match window {
            Ok(handle) => main_window.set(Some(handle.window_id())),
            Err(error) => {
                eprintln!("could not open the window: {error:#}");
                cx.quit();
                return;
            }
        }
        cx.activate(true);
    });
    ExitCode::SUCCESS
}
