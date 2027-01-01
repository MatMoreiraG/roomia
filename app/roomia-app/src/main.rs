//! roomia-app: one window with the rooms sidebar and the selected room's view.
//! Reads go through roomia-core in process, on background threads, in read-only mode. Writes
//! (settings, theme, budgets.toml, room.toml, routing.toml, a new profile) go only through core
//! functions that check new content and refuse to overwrite an edit made on disk since the read;
//! room setting changes are logged as `user (app)`. It never writes the registry or job files.
//! Its own state is one file, the room remembered for `startup.room = "last"`. Processes it
//! starts are itself (the window child watched by a waiting parent, `crash::supervise`), a
//! room's leader, `roomia --room ROOM lead ACCOUNT` on Start, and the roomia commands behind
//! Refresh, Cancel and the model test.

mod crash;
mod logger;
mod memory_log;
mod state;
mod theme;
mod views;
mod watch;

use std::{
    borrow::Cow,
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

use gpui::{
    AppContext, Bounds, SharedString, TitlebarOptions, WindowBounds, WindowOptions, px, size,
};

use state::settings::SettingsSource;
use theme::{Theme, ThemeSource};

const USAGE: &str = "usage: roomia-app [--room DIR] [--theme FILE] [--hardware FILE] [--roomia FILE] [--exit-after-ms MS]
       roomia-app --print-theme
       roomia-app --check FILE
       roomia-app --list-rooms [--all]

  --room DIR         select this room at start (its project folder or room folder)
  --theme FILE       override the theme file selected in Settings > Appearance
  --hardware FILE    hardware file to use and watch (default: hardware.toml in the roomia config folder)
  --roomia FILE      roomia binary for leader starts and quota refresh (default: beside the app, then PATH)
  --exit-after-ms MS quit after MS milliseconds (for start-up checks)
  --print-theme      print the default Tokyo Night Storm theme file and exit
  --check FILE       check a theme file without opening a window: prints path:line, the key, why and
                     a suggestion; exit 0 when it loads, 1 when not (contrast warnings do not fail)
  --list-rooms       print the sidebar's rooms and how long reading them took, then exit
  --all              with --list-rooms, include temporary and missing rooms";

struct Args {
    room: Option<PathBuf>,
    theme: Option<PathBuf>,
    hardware: Option<PathBuf>,
    roomia: Option<PathBuf>,
    exit_after: Option<Duration>,
    check: Option<PathBuf>,
    print_theme: bool,
    list_rooms: bool,
    all: bool,
    /// Hidden: open one invisible window, print the card and quit (see `gpu::probe`).
    gpu_probe: bool,
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut parsed = Args {
        room: None,
        theme: None,
        hardware: None,
        roomia: None,
        exit_after: None,
        check: None,
        print_theme: false,
        list_rooms: false,
        all: false,
        gpu_probe: false,
    };
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--room" => parsed.room = Some(value()?.into()),
            "--theme" => parsed.theme = Some(value()?.into()),
            "--hardware" => parsed.hardware = Some(value()?.into()),
            "--roomia" => parsed.roomia = Some(value()?.into()),
            "--exit-after-ms" => {
                let ms = value()?
                    .parse()
                    .map_err(|_| "--exit-after-ms needs a number of milliseconds")?;
                parsed.exit_after = Some(Duration::from_millis(ms));
            }
            "--check" => parsed.check = Some(value()?.into()),
            "--print-theme" => parsed.print_theme = true,
            "--list-rooms" => parsed.list_rooms = true,
            "--all" => parsed.all = true,
            "--gpu-probe" => parsed.gpu_probe = true,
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

/// `--check FILE`: prints the report and gives the exit code, 0 when the theme loads.
fn check_theme(path: &Path) -> u8 {
    match theme::check_file(path) {
        Ok(lines) => {
            for line in lines {
                println!("{line}");
            }
            0
        }
        Err(report) => {
            eprintln!("{report}");
            1
        }
    }
}

/// Registers the bundled Inter Tight. They are static faces because GPUI draws a variable font
/// at weight 400 only.
fn add_fonts(cx: &gpui::App) {
    let fonts: [&'static [u8]; 4] = [
        include_bytes!("../assets/fonts/inter-tight/InterTight-400.ttf"),
        include_bytes!("../assets/fonts/inter-tight/InterTight-500.ttf"),
        include_bytes!("../assets/fonts/inter-tight/InterTight-600.ttf"),
        include_bytes!("../assets/fonts/inter-tight/InterTight-700.ttf"),
    ];
    if let Err(error) = cx
        .text_system()
        .add_fonts(fonts.into_iter().map(Cow::Borrowed).collect())
    {
        eprintln!("fonts: could not load the bundled Inter Tight: {error:#}");
    }
}

/// The empty content of the probe window.
struct ProbeView;

impl gpui::Render for ProbeView {
    fn render(
        &mut self,
        _: &mut gpui::Window,
        _: &mut gpui::Context<Self>,
    ) -> impl gpui::IntoElement {
        gpui::div()
    }
}

/// `--gpu-probe`: the child of the start-up probe. Prepares the card as usual (without probing
/// again), opens one hidden window, prints `GPU_PROBE=<device name>` (or `none`) and quits. It
/// never writes settings and never touches the room.
fn gpu_probe() -> ExitCode {
    let preference = roomia_core::settings::SettingsFile::load_default()
        .map(|file| file.settings().render.gpu.clone())
        .unwrap_or_else(|_| roomia_core::settings::Render::default().gpu);
    gpu::prepare(&preference, None);
    let opened = std::rc::Rc::new(std::cell::Cell::new(false));
    let flag = opened.clone();
    gpui_platform::application().run(move |cx| {
        add_fonts(cx);
        let window = cx.open_window(
            WindowOptions {
                show: false,
                focus: false,
                ..Default::default()
            },
            |window, _cx| -> gpui::Entity<ProbeView> {
                let name = window.gpu_specs().map(|specs| specs.device_name);
                println!("GPU_PROBE={}", name.as_deref().unwrap_or("none"));
                // `cx.quit()` does not end the process on every platform, so the child ends
                // itself here once the line is out.
                let _ = std::io::Write::flush(&mut std::io::stdout());
                std::process::exit(0)
            },
        );
        cx.spawn(async move |cx| {
            flag.set(window.await.is_ok());
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
    if opened.get() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn main() -> ExitCode {
    let args = match parse_args(std::env::args().skip(1)) {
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
    if args.gpu_probe {
        return gpu_probe();
    }
    if let Some(path) = &args.check {
        return ExitCode::from(check_theme(path));
    }
    if args.print_theme {
        print!("{}", Theme::default().to_toml());
        return ExitCode::SUCCESS;
    }
    if args.list_rooms {
        return list_rooms(args.all);
    }
    // Only the window runs under a waiting parent. In the parent this never returns; keep it
    // ahead of everything that starts a thread or prints.
    let gpu_oom = crash::supervise();

    // The first hardware read happens here too; parsing is lenient, so warnings ride along
    // for the Performance page instead of refusing the file.
    let mut hardware_source = state::hardware::HardwareSource::new(
        args.hardware.clone().or_else(state::hardware::default_path),
    );
    let hardware = hardware_source.poll().unwrap_or_default();
    if !hardware.warnings.is_empty() {
        eprintln!("hardware: {}", hardware.warnings.join("; "));
    }
    let mut settings_source = SettingsSource::new(roomia_core::settings::path());
    let settings = settings_source
        .poll()
        .unwrap_or_else(|| Err("HOME or XDG_CONFIG_HOME is required to find settings.json".into()));
    if let Err(problem) = &settings {
        eprintln!("settings: {problem}; using the default settings");
    }
    let language = settings
        .as_ref()
        .map_or("", |file| file.settings().language.as_str());
    roomia_i18n::select(language);
    // Before any thread starts: leaders and agents inherit the limit (issue 430).
    if let Some(warning) = roomia_core::realtime::protect() {
        eprintln!("{warning}");
    }
    // Read the theme before opening a window. Later changes come from the file watcher.
    let choice = settings
        .as_ref()
        .map_or("", |file| file.settings().theme_file.as_str());
    let mut source = ThemeSource::new(theme::default_path(), args.theme);
    let (theme, problem) = source
        .poll(choice, false)
        .expect("the first poll reads the theme")
        .settle(true);
    let theme = theme.unwrap_or_default();
    if let Some(problem) = &problem {
        eprintln!("theme: {}", problem.notice());
    }
    let mut preference = settings
        .as_ref()
        .map(|file| file.settings().render.gpu.clone())
        .unwrap_or_else(|_| roomia_core::settings::Render::default().gpu);
    // Restarted after the GPU ran out of memory: this run stays off the discrete card.
    if gpu_oom.is_some() {
        preference = "integrated".into();
    }
    let gpu_choice = gpu::prepare(&preference, Some(&gpu::run_probe));
    // After `gpu::prepare`: it needs a single-threaded process, and this starts threads.
    crash::init();
    // Before GPUI starts, so its GPU errors reach `app.log`.
    logger::init();
    // After `crash::init`, so the line reaches `app.log`.
    if let Some(line) = &gpu_oom {
        eprintln!("gpu: restarted on the integrated card after: {line}");
        crash::event("restarted after GPU out of memory");
    }
    let options = views::Options {
        room: args.room,
        exit_after: args.exit_after,
        theme_problem: problem,
        roomia: args.roomia,
        settings,
        hardware,
    };

    gpui_platform::application().run(move |cx| {
        add_fonts(cx);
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
                // The renderer exists now; say once which card it is drawing on.
                let adapter = window.gpu_specs().map(|specs| specs.device_name);
                eprintln!("GPU={}", gpu_choice.report(adapter.as_deref()));
                let app = cx.new(|cx| {
                    crash::watch_window(window, cx);
                    // Gaining or losing focus repaints at once, so the globe ticker (which stops while
                    // the window is unfocused or on battery) starts again when the window comes back.
                    cx.observe_window_activation(window, |_, _, cx| cx.notify())
                        .detach();
                    views::RoomiaApp::new(
                        theme,
                        source,
                        settings_source,
                        hardware_source,
                        options,
                        window,
                        cx,
                    )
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
        cx.spawn(async move |cx| {
            let window = window.await;
            cx.update(|cx| {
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
        })
        .detach();
    });
    crash::finish();
    ExitCode::SUCCESS
}

/// Picks the graphics card before GPUI starts.
///
/// GPUI's wgpu renderer sorts adapters by `ZED_DEVICE_ID`, compositor card, then discrete before
/// integrated; listing loads each driver, and NVIDIA's wakes a suspended discrete card. For
/// `integrated`, only where the user has not set them, the app sets `ZED_DEVICE_ID` (integrated
/// card's PCI device id), `VK_DRIVER_FILES` and `VK_ICD_FILENAMES` (that vendor's Vulkan
/// manifests), and `__EGL_VENDOR_LIBRARY_FILENAMES` (EGL manifests without NVIDIA's).
/// `discrete` sets only `ZED_DEVICE_ID` then probes via a child `roomia-app --gpu-probe` (one
/// hidden window, three second limit); failure, timeout or no GPU prints one line, undoes the
/// variables, falls back to `integrated` and `GPU=` says `probe failed`. Startup `auto` uses
/// `integrated` on battery and a discrete card on mains when available; otherwise the renderer
/// chooses. `ROOMIA_GPU_SET` records the variables set so a child from an integrated terminal
/// clears inherited app choices but keeps any the user set.
mod gpu {
    use std::{
        env, fs,
        io::Read,
        path::{Path, PathBuf},
        process::{Command, Stdio},
        time::{Duration, Instant},
    };

    const INTEL: u32 = 0x8086;
    const NVIDIA: u32 = 0x10de;
    const AMD: u32 = 0x1002;
    const MARKER: &str = "ROOMIA_GPU_SET";

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Preference {
        Integrated,
        Discrete,
        Auto,
    }

    impl Preference {
        pub fn parse(text: &str) -> Self {
            match text {
                "discrete" => Self::Discrete,
                "auto" => Self::Auto,
                "integrated" => Self::Integrated,
                _ => Self::Auto,
            }
        }

        fn name(self) -> &'static str {
            match self {
                Self::Integrated => "integrated",
                Self::Discrete => "discrete",
                Self::Auto => "auto",
            }
        }
    }

    /// What `/sys/class/power_supply` says about the mains.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub enum Power {
        /// A mains supply is online.
        Mains,
        /// A mains supply exists and none is online.
        Battery,
        /// No mains supply to read.
        Unknown,
    }

    /// What `/sys/class/power_supply` says about the machine's power and form factor.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct PowerInfo {
        pub power: Power,
        /// `Some(true)` when a `Battery` supply is present, `Some(false)` when
        /// `/sys/class/power_supply` was read and had no `Battery`, `None` when it could not be
        /// read.
        pub is_laptop: Option<bool>,
    }

    /// A display controller on the PCI bus.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Card {
        pub slot: String,
        pub vendor: u32,
        pub device: u32,
        /// The firmware's primary display card.
        pub boot_vga: bool,
    }

    impl Card {
        /// Intel cards are integrated; NVIDIA cards are not; anything else counts as integrated
        /// when it is the firmware's primary card next to another one.
        fn integrated(&self, count: usize) -> bool {
            match self.vendor {
                INTEL => true,
                NVIDIA => false,
                _ => self.boot_vga && count > 1,
            }
        }
    }

    /// What was chosen, for the start-up line.
    #[derive(Debug)]
    pub struct Choice {
        preference: Preference,
        card: Option<Card>,
        /// Variables set for the renderer, and ones the user had already set.
        set: Vec<&'static str>,
        kept: Vec<&'static str>,
        /// The discrete probe failed and the integrated card was chosen instead.
        probe_failed: bool,
    }

    impl Choice {
        /// `adapter` is the renderer's own name for the card it opened.
        pub fn report(&self, adapter: Option<&str>) -> String {
            let mut line = adapter.unwrap_or("unknown adapter").to_owned();
            line.push_str(&format!(" (render.gpu={}", self.preference.name()));
            if let Some(card) = &self.card {
                line.push_str(&format!(
                    ", asked for {:04x}:{:04x} at {}",
                    card.vendor, card.device, card.slot
                ));
            }
            if !self.set.is_empty() {
                line.push_str(&format!(", set {}", self.set.join(" ")));
            }
            if !self.kept.is_empty() {
                line.push_str(&format!(", kept the user's {}", self.kept.join(" ")));
            }
            if self.probe_failed {
                line.push_str(", probe failed");
            }
            line.push(')');
            line
        }
    }

    /// The process environment as `prepare` uses it; tests pass a fake.
    pub trait Vars {
        fn get(&self, name: &str) -> Option<String>;
        fn is_set(&self, name: &str) -> bool;
        fn set(&mut self, name: &'static str, value: &str);
        fn remove(&mut self, name: &str);
    }

    struct ProcessVars;

    impl Vars for ProcessVars {
        fn get(&self, name: &str) -> Option<String> {
            env::var(name).ok()
        }

        fn is_set(&self, name: &str) -> bool {
            env::var_os(name).is_some()
        }

        fn set(&mut self, name: &'static str, value: &str) {
            // SAFETY: called from `main` before GPUI or anything else has started a thread,
            // so nothing can read the environment concurrently. The probe child is spawned
            // from this same single-threaded process.
            unsafe { env::set_var(name, value) };
        }

        fn remove(&mut self, name: &str) {
            // SAFETY: as in `set`, still single-threaded.
            unsafe { env::remove_var(name) };
        }
    }

    /// Longest the probe child may take.
    const PROBE_LIMIT: Duration = Duration::from_secs(8);

    /// Runs `roomia-app --gpu-probe` with this process's environment and returns the device name
    /// it printed. Kills the child after three seconds.
    pub fn run_probe() -> Result<String, String> {
        let exe = env::current_exe().map_err(|error| format!("no executable path: {error}"))?;
        let mut child = Command::new(exe)
            .arg("--gpu-probe")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("could not start: {error}"))?;
        let start = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if start.elapsed() >= PROBE_LIMIT => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("timed out after 8 seconds".into());
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("could not wait: {error}"));
                }
            }
        };
        let mut output = String::new();
        if let Some(mut stdout) = child.stdout.take() {
            let _ = stdout.read_to_string(&mut output);
        }
        if !status.success() {
            return Err(format!("probe {status}"));
        }
        parse_probe(&output)
    }

    /// The device name from the probe's `GPU_PROBE=` line; `none` is a failure.
    pub fn parse_probe(output: &str) -> Result<String, String> {
        match output
            .lines()
            .find_map(|line| line.strip_prefix("GPU_PROBE="))
        {
            Some("none") => Err("no GPU specs".into()),
            Some(name) => Ok(name.trim().to_owned()),
            None => Err("no GPU_PROBE line".into()),
        }
    }

    pub type Probe<'a> = Option<&'a dyn Fn() -> Result<String, String>>;

    #[cfg(target_os = "linux")]
    fn system_power() -> PowerInfo {
        power_info(Path::new("/sys/class/power_supply"))
    }

    #[cfg(not(target_os = "linux"))]
    fn system_power() -> PowerInfo {
        PowerInfo {
            power: Power::Unknown,
            is_laptop: None,
        }
    }

    /// Lists the cards, decides, and sets the renderer's variables. Call before any thread
    /// starts. `probe` tests the discrete card in a child process before the app commits to it;
    /// the child itself passes `None`.
    pub fn prepare(preference: &str, probe: Probe) -> Choice {
        let cards = cards(Path::new("/sys/bus/pci/devices"));
        let power = system_power();
        let wanted = |card: &Card, preference: Preference| {
            environment(
                card,
                preference,
                &manifests(&vulkan_dirs()),
                &manifests(&egl_dirs()),
            )
        };
        decide(
            Preference::parse(preference),
            &cards,
            power,
            &wanted,
            &mut ProcessVars,
            probe,
        )
    }

    /// The vendor's short name, for messages.
    fn vendor_name(vendor: u32) -> String {
        match vendor {
            INTEL => "Intel".into(),
            NVIDIA => "NVIDIA".into(),
            AMD => "AMD".into(),
            other => format!("{other:04x}"),
        }
    }

    /// Whether the adapter that answered belongs to the vendor of the card that was asked for.
    /// Matches the name case-insensitively; an unknown vendor accepts any name.
    pub fn adapter_matches(vendor: u32, adapter: &str) -> bool {
        let name = adapter.to_lowercase();
        match vendor {
            NVIDIA => name.contains("nvidia"),
            INTEL => name.contains("intel"),
            AMD => name.contains("amd") || name.contains("radeon"),
            _ => true,
        }
    }

    type Wanted<'a> = &'a dyn Fn(&Card, Preference) -> Vec<(&'static str, String)>;

    /// Removes GPU variables that an earlier roomia-app set and the user did not change.
    fn clear_inherited(vars: &mut dyn Vars) {
        let Some(raw) = vars.get(MARKER) else {
            return;
        };
        if let Ok(pairs) = serde_json::from_str::<Vec<(String, String)>>(&raw) {
            for (name, recorded) in pairs {
                if vars.get(&name).as_deref() == Some(recorded.as_str()) {
                    vars.remove(&name);
                }
            }
        }
        vars.remove(MARKER);
    }

    /// Records the variables `choice` set so a child process can distinguish them from user edits.
    fn write_marker(vars: &mut dyn Vars, choice: &Choice) {
        if choice.set.is_empty() {
            return;
        }
        let pairs: Vec<(&'static str, String)> = choice
            .set
            .iter()
            .filter_map(|&name| vars.get(name).map(|value| (name, value)))
            .collect();
        if !pairs.is_empty()
            && let Ok(encoded) = serde_json::to_string(&pairs)
        {
            vars.set(MARKER, &encoded);
        }
    }

    fn decide(
        requested: Preference,
        cards: &[Card],
        power: PowerInfo,
        wanted: Wanted,
        vars: &mut dyn Vars,
        probe: Probe,
    ) -> Choice {
        if probe.is_some() {
            clear_inherited(vars);
        }
        let choice = decide_choice(requested, cards, power, wanted, vars, probe);
        if probe.is_some() {
            write_marker(vars, &choice);
        }
        choice
    }

    fn decide_choice(
        requested: Preference,
        cards: &[Card],
        power: PowerInfo,
        wanted: Wanted,
        vars: &mut dyn Vars,
        probe: Probe,
    ) -> Choice {
        let preference = effective(requested, cards, power, probe.is_none());
        match (requested, preference) {
            (Preference::Auto, Preference::Integrated) => {
                if power.power == Power::Battery {
                    eprintln!("render.gpu=auto: on battery power, using integrated");
                } else {
                    eprintln!("render.gpu=auto: no discrete card, using integrated");
                }
            }
            (Preference::Auto, Preference::Discrete) => {
                if power.is_laptop == Some(false) {
                    eprintln!("render.gpu=auto: desktop with a discrete card, using discrete");
                } else {
                    eprintln!(
                        "render.gpu=auto: on mains power with a discrete card, using discrete"
                    );
                }
            }
            _ => {}
        }
        let choice = apply(cards, preference, wanted, vars);
        let (Preference::Discrete, Some(card), Some(probe)) = (preference, &choice.card, probe)
        else {
            return choice;
        };
        let reason = match probe() {
            Ok(adapter) if adapter_matches(card.vendor, &adapter) => return choice,
            Ok(adapter) => format!("asked {}, got {adapter}", vendor_name(card.vendor)),
            Err(reason) => reason,
        };
        eprintln!(
            "render.gpu={}: discrete probe failed ({reason}), falling back to integrated",
            requested.name()
        );
        for name in &choice.set {
            vars.remove(name);
        }
        let mut choice = apply(cards, Preference::Integrated, wanted, vars);
        choice.probe_failed = true;
        choice
    }

    /// Picks the card for `preference` and sets the variables the user has not set.
    fn apply(
        cards: &[Card],
        preference: Preference,
        wanted: Wanted,
        vars: &mut dyn Vars,
    ) -> Choice {
        let card = pick(cards, preference).cloned();
        let mut choice = Choice {
            preference,
            card: card.clone(),
            set: Vec::new(),
            kept: Vec::new(),
            probe_failed: false,
        };
        let Some(card) = card else {
            return choice;
        };
        for (name, value) in wanted(&card, preference) {
            if vars.is_set(name) {
                choice.kept.push(name);
                continue;
            }
            vars.set(name, &value);
            choice.set.push(name);
        }
        choice
    }

    pub fn cards(root: &Path) -> Vec<Card> {
        let Ok(entries) = fs::read_dir(root) else {
            return Vec::new();
        };
        let hex = |path: PathBuf| {
            let text = fs::read_to_string(path).ok()?;
            u32::from_str_radix(text.trim().trim_start_matches("0x"), 16).ok()
        };
        let mut cards: Vec<Card> = entries
            .flatten()
            .filter_map(|entry| {
                let dir = entry.path();
                // Class 0x03xxxx: display controllers.
                if hex(dir.join("class"))? >> 16 != 0x03 {
                    return None;
                }
                Some(Card {
                    slot: entry.file_name().to_string_lossy().into_owned(),
                    vendor: hex(dir.join("vendor"))?,
                    device: hex(dir.join("device"))?,
                    boot_vga: fs::read_to_string(dir.join("boot_vga"))
                        .is_ok_and(|text| text.trim() == "1"),
                })
            })
            .collect();
        cards.sort_by(|a, b| a.slot.cmp(&b.slot));
        cards
    }

    pub fn pick(cards: &[Card], preference: Preference) -> Option<&Card> {
        // With one card there is nothing to choose and nothing to keep asleep.
        if cards.len() < 2 {
            return None;
        }
        match preference {
            Preference::Integrated => cards.iter().find(|card| card.integrated(cards.len())),
            Preference::Discrete => cards.iter().find(|card| !card.integrated(cards.len())),
            Preference::Auto => None,
        }
    }

    /// The effective preference after the start-up probe.
    ///
    /// Uses [`crate::state::hardware_auto::probe_gpu`] when `preference` is `auto`, nothing has
    /// been probed yet (`!already_probed`), and the Linux sysfs inputs are readable. Explicit
    /// `integrated` / `discrete` choices and unreadable inputs keep `preference` unchanged.
    pub fn effective(
        preference: Preference,
        cards: &[Card],
        power: PowerInfo,
        already_probed: bool,
    ) -> Preference {
        if cards.is_empty() {
            return preference;
        }
        let Some(is_laptop) = power.is_laptop else {
            return preference;
        };
        let on_mains = match (is_laptop, power.power) {
            (_, Power::Mains) => true,
            (_, Power::Battery) => false,
            (true, Power::Unknown) => return preference,
            (false, Power::Unknown) => true,
        };
        let card_list: Vec<(&str, bool)> = cards
            .iter()
            .map(|card| (card.slot.as_str(), !card.integrated(cards.len())))
            .collect();
        match crate::state::hardware_auto::probe_gpu(
            preference.name(),
            already_probed,
            &card_list,
            on_mains,
            is_laptop,
        ) {
            Some(crate::state::hardware_auto::Gpu::Discrete) => Preference::Discrete,
            Some(crate::state::hardware_auto::Gpu::Integrated) => Preference::Integrated,
            None => preference,
        }
    }

    // Read from sysfs, which only Linux has.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn read_trim(path: &Path) -> Option<String> {
        fs::read_to_string(path)
            .ok()
            .map(|text| text.trim().to_owned())
    }

    /// Reads mains status and laptop (battery presence) from `/sys/class/power_supply`.
    // Read from sysfs, which only Linux has.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn power_info(root: &Path) -> PowerInfo {
        let Ok(entries) = fs::read_dir(root) else {
            return PowerInfo {
                power: Power::Unknown,
                is_laptop: None,
            };
        };
        let dirs: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        let has_battery = dirs
            .iter()
            .any(|dir| read_trim(&dir.join("type")).as_deref() == Some("Battery"));
        let mains: Vec<&PathBuf> = dirs
            .iter()
            .filter(|dir| read_trim(&dir.join("type")).as_deref() == Some("Mains"))
            .collect();
        let power = if mains.is_empty() {
            Power::Unknown
        } else if mains
            .iter()
            .any(|dir| read_trim(&dir.join("online")).as_deref() == Some("1"))
        {
            Power::Mains
        } else if mains
            .iter()
            .any(|dir| read_trim(&dir.join("online")).as_deref() == Some("0"))
        {
            Power::Battery
        } else {
            Power::Unknown
        };
        PowerInfo {
            power,
            is_laptop: Some(has_battery),
        }
    }

    /// The mains reading from `/sys/class/power_supply`, by each `Mains` supply's `online`
    /// file. `Unknown` without a mains supply.
    #[cfg(test)]
    pub fn power_source(root: &Path) -> Power {
        power_info(root).power
    }

    /// The vendor a driver library belongs to, from its file name.
    fn library_vendor(library: &str) -> Option<u32> {
        let library = library.to_ascii_lowercase();
        if library.contains("nvidia") || library.contains("nouveau") {
            Some(NVIDIA)
        } else if library.contains("intel") {
            Some(INTEL)
        } else if library.contains("radeon") || library.contains("amd") {
            Some(AMD)
        } else {
            None
        }
    }

    /// The variables to set for `card`. `vulkan` and `egl` are the driver manifests found,
    /// with the library each one loads.
    pub fn environment(
        card: &Card,
        preference: Preference,
        vulkan: &[(PathBuf, String)],
        egl: &[(PathBuf, String)],
    ) -> Vec<(&'static str, String)> {
        let mut set = vec![("ZED_DEVICE_ID", format!("{:04x}", card.device))];
        if preference != Preference::Integrated {
            return set;
        }
        let join = |files: Vec<&PathBuf>| {
            files
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(":")
        };
        let drivers: Vec<&PathBuf> = vulkan
            .iter()
            .filter(|(_, library)| library_vendor(library) == Some(card.vendor))
            .map(|(path, _)| path)
            .collect();
        if !drivers.is_empty() {
            let files = join(drivers);
            set.push(("VK_DRIVER_FILES", files.clone()));
            set.push(("VK_ICD_FILENAMES", files));
        }
        if card.vendor != NVIDIA {
            let vendors: Vec<&PathBuf> = egl
                .iter()
                .filter(|(_, library)| library_vendor(library) != Some(NVIDIA))
                .map(|(path, _)| path)
                .collect();
            if !vendors.is_empty() && vendors.len() < egl.len() {
                set.push(("__EGL_VENDOR_LIBRARY_FILENAMES", join(vendors)));
            }
        }
        set
    }

    fn env_dirs(name: &str, default: &str) -> Vec<PathBuf> {
        env::var(name)
            .ok()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| default.to_owned())
            .split(':')
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .collect()
    }

    fn home_dir(name: &str, under_home: &str) -> Option<PathBuf> {
        env::var_os(name)
            .map(PathBuf::from)
            .or_else(|| env::var_os("HOME").map(|home| Path::new(&home).join(under_home)))
    }

    /// The Vulkan loader's driver manifest folders, in its search order.
    fn vulkan_dirs() -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        dirs.extend(home_dir("XDG_CONFIG_HOME", ".config"));
        dirs.extend(env_dirs("XDG_CONFIG_DIRS", "/etc/xdg"));
        dirs.push(PathBuf::from("/etc"));
        dirs.extend(home_dir("XDG_DATA_HOME", ".local/share"));
        dirs.extend(env_dirs("XDG_DATA_DIRS", "/usr/local/share:/usr/share"));
        dirs.into_iter()
            .map(|dir| dir.join("vulkan/icd.d"))
            .collect()
    }

    /// libglvnd's EGL vendor manifest folders.
    fn egl_dirs() -> Vec<PathBuf> {
        let mut dirs = vec![PathBuf::from("/etc/glvnd/egl_vendor.d")];
        dirs.extend(
            env_dirs("XDG_DATA_DIRS", "/usr/local/share:/usr/share")
                .into_iter()
                .map(|dir| dir.join("glvnd/egl_vendor.d")),
        );
        dirs
    }

    /// Every `*.json` manifest in `dirs` with the library it names (`ICD.library_path`).
    fn manifests(dirs: &[PathBuf]) -> Vec<(PathBuf, String)> {
        let mut found: Vec<(PathBuf, String)> = Vec::new();
        for dir in dirs {
            let Ok(entries) = fs::read_dir(dir) else {
                continue;
            };
            let mut files: Vec<PathBuf> = entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
                .collect();
            files.sort();
            for path in files {
                let library = fs::read_to_string(&path)
                    .ok()
                    .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
                    .and_then(|json| json["ICD"]["library_path"].as_str().map(str::to_owned));
                if let Some(library) = library
                    && !found.iter().any(|(known, _)| known == &path)
                {
                    found.push((path, library));
                }
            }
        }
        found
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn card(slot: &str, vendor: u32, device: u32, boot_vga: bool) -> Card {
            Card {
                slot: slot.into(),
                vendor,
                device,
                boot_vga,
            }
        }

        #[derive(Default)]
        struct FakeVars(std::collections::BTreeMap<String, String>);

        impl Vars for FakeVars {
            fn get(&self, name: &str) -> Option<String> {
                self.0.get(name).cloned()
            }
            fn is_set(&self, name: &str) -> bool {
                self.0.contains_key(name)
            }
            fn set(&mut self, name: &'static str, value: &str) {
                self.0.insert(name.into(), value.into());
            }
            fn remove(&mut self, name: &str) {
                self.0.remove(name);
            }
        }

        fn laptop_power(power: Power) -> PowerInfo {
            PowerInfo {
                power,
                is_laptop: Some(true),
            }
        }

        fn run(
            requested: Preference,
            power: Power,
            vars: &mut FakeVars,
            probe: &dyn Fn() -> Result<String, String>,
        ) -> (Choice, usize) {
            let cards = [
                card("0000:00:02.0", INTEL, 0xa7ab, true),
                card("0000:01:00.0", NVIDIA, 0x2d98, false),
            ];
            let wanted = |card: &Card, _: Preference| {
                vec![("ZED_DEVICE_ID", format!("{:04x}", card.device))]
            };
            let calls = std::cell::Cell::new(0);
            let counted = || {
                calls.set(calls.get() + 1);
                probe()
            };
            let choice = decide(
                requested,
                &cards,
                laptop_power(power),
                &wanted,
                vars,
                Some(&counted),
            );
            (choice, calls.get())
        }

        fn fails() -> Result<String, String> {
            Err("timed out".into())
        }

        fn works() -> Result<String, String> {
            Ok("NVIDIA GeForce RTX 5060 Laptop GPU".into())
        }

        fn answered_by_intel() -> Result<String, String> {
            Ok("Intel(R) Graphics (RPL-P)".into())
        }

        #[test]
        fn adapter_must_belong_to_the_asked_vendor() {
            assert!(adapter_matches(NVIDIA, "NVIDIA GeForce RTX 5060"));
            assert!(!adapter_matches(NVIDIA, "Intel(R) Graphics (RPL-P)"));
            assert!(adapter_matches(INTEL, "Intel(R) Graphics (RPL-P)"));
            assert!(adapter_matches(AMD, "AMD Radeon Graphics"));
            assert!(adapter_matches(AMD, "Radeon RX 7600"));
            assert!(!adapter_matches(AMD, "NVIDIA GeForce"));
            assert!(adapter_matches(0x1234, "Anything"));
        }

        #[test]
        fn probe_answered_by_another_vendor_falls_back() {
            let mut vars = FakeVars::default();
            let (choice, _) = run(
                Preference::Discrete,
                Power::Mains,
                &mut vars,
                &answered_by_intel,
            );
            assert!(choice.probe_failed);
            assert_eq!(choice.preference, Preference::Integrated);
            assert_eq!(
                vars.0.get("ZED_DEVICE_ID").map(String::as_str),
                Some("a7ab")
            );
        }

        #[test]
        fn probe_is_skipped_for_integrated_and_for_auto_on_battery() {
            let mut vars = FakeVars::default();
            let (choice, calls) = run(Preference::Integrated, Power::Mains, &mut vars, &fails);
            assert_eq!((calls, choice.probe_failed), (0, false));
            let (choice, calls) = run(Preference::Auto, Power::Battery, &mut vars, &fails);
            assert_eq!((calls, choice.probe_failed), (0, false));
        }

        #[test]
        fn probe_runs_for_discrete_and_for_auto_on_mains() {
            let (_, calls) = run(
                Preference::Discrete,
                Power::Battery,
                &mut FakeVars::default(),
                &works,
            );
            assert_eq!(calls, 1);
            let (_, calls) = run(
                Preference::Auto,
                Power::Mains,
                &mut FakeVars::default(),
                &works,
            );
            assert_eq!(calls, 1);
        }

        #[test]
        fn failed_probe_falls_back_to_integrated_and_removes_its_variables() {
            let mut vars = FakeVars::default();
            let (choice, _) = run(Preference::Discrete, Power::Mains, &mut vars, &fails);
            assert!(choice.probe_failed);
            assert_eq!(choice.preference, Preference::Integrated);
            assert_eq!(choice.card.as_ref().map(|card| card.vendor), Some(INTEL));
            assert_eq!(
                vars.0.get("ZED_DEVICE_ID").map(String::as_str),
                Some("a7ab")
            );
            assert!(choice.report(None).contains("probe failed"));
        }

        #[test]
        fn failed_probe_leaves_the_users_own_variables() {
            let mut vars = FakeVars::default();
            vars.set("ZED_DEVICE_ID", "beef");
            let (choice, _) = run(Preference::Discrete, Power::Mains, &mut vars, &fails);
            assert!(choice.probe_failed);
            assert_eq!(
                vars.0.get("ZED_DEVICE_ID").map(String::as_str),
                Some("beef")
            );
        }

        #[test]
        fn passing_probe_keeps_the_discrete_choice() {
            let mut vars = FakeVars::default();
            let (choice, _) = run(Preference::Discrete, Power::Mains, &mut vars, &works);
            assert!(!choice.probe_failed);
            assert_eq!(choice.preference, Preference::Discrete);
            assert_eq!(
                vars.0.get("ZED_DEVICE_ID").map(String::as_str),
                Some("2d98")
            );
        }

        #[test]
        fn inherited_variables_with_matching_marker_are_cleared_and_rechosen() {
            let mut vars = FakeVars::default();
            let (first, _) = run(Preference::Integrated, Power::Mains, &mut vars, &works);
            assert_eq!(first.set, ["ZED_DEVICE_ID"]);
            assert_eq!(vars.get("ZED_DEVICE_ID").as_deref(), Some("a7ab"));
            assert!(vars.is_set(MARKER));

            let (second, _) = run(Preference::Discrete, Power::Mains, &mut vars, &works);
            assert!(second.kept.is_empty());
            assert_eq!(second.set, ["ZED_DEVICE_ID"]);
            assert_eq!(vars.get("ZED_DEVICE_ID").as_deref(), Some("2d98"));
            assert_eq!(
                vars.get(MARKER).as_deref(),
                Some(r#"[["ZED_DEVICE_ID","2d98"]]"#)
            );

            let (fallback, _) = run(Preference::Discrete, Power::Mains, &mut vars, &fails);
            assert!(fallback.probe_failed);
            assert_eq!(vars.get("ZED_DEVICE_ID").as_deref(), Some("a7ab"));
            assert_eq!(
                vars.get(MARKER).as_deref(),
                Some(r#"[["ZED_DEVICE_ID","a7ab"]]"#)
            );
        }

        #[test]
        fn variable_whose_value_differs_from_marker_is_kept() {
            // With a marker from an earlier run, and with no marker at all.
            for (earlier_run, preference) in [
                (true, Preference::Discrete),
                (false, Preference::Integrated),
            ] {
                let mut vars = FakeVars::default();
                if earlier_run {
                    run(Preference::Integrated, Power::Mains, &mut vars, &works);
                }
                vars.set("ZED_DEVICE_ID", "beef");

                let (choice, _) = run(preference, Power::Mains, &mut vars, &works);
                assert_eq!(choice.kept, ["ZED_DEVICE_ID"]);
                assert!(choice.set.is_empty());
                assert_eq!(vars.get("ZED_DEVICE_ID").as_deref(), Some("beef"));
                assert!(!vars.is_set(MARKER));
            }
        }

        #[test]
        fn probe_output_parses() {
            assert_eq!(parse_probe("GPU_PROBE=Foo Bar\n"), Ok("Foo Bar".into()));
            assert!(parse_probe("GPU_PROBE=none\n").is_err());
            assert!(parse_probe("").is_err());
        }

        #[test]
        fn picks_the_integrated_or_discrete_card_and_nothing_for_one_card() {
            let intel = card("0000:00:02.0", INTEL, 0xa7ab, true);
            let nvidia = card("0000:01:00.0", NVIDIA, 0x2d98, false);
            let both = [intel.clone(), nvidia.clone()];
            assert_eq!(pick(&both, Preference::Integrated), Some(&intel));
            assert_eq!(pick(&both, Preference::Discrete), Some(&nvidia));
            assert_eq!(pick(&both, Preference::Auto), None);
            assert_eq!(pick(&both[..1], Preference::Integrated), None);
            // An AMD APU next to an NVIDIA card: the firmware's primary card is integrated.
            let apu = card("0000:05:00.0", AMD, 0x1681, true);
            assert_eq!(
                pick(&[nvidia.clone(), apu.clone()], Preference::Integrated),
                Some(&apu)
            );
            assert_eq!(Preference::parse("integrated"), Preference::Integrated);
            assert_eq!(Preference::parse("bogus"), Preference::Auto);
        }

        #[test]
        fn keeps_other_vendors_drivers_out_for_the_integrated_card() {
            let intel = card("0000:00:02.0", INTEL, 0xa7ab, true);
            let manifest = |path: &str, library: &str| (PathBuf::from(path), library.to_owned());
            let vulkan = [
                manifest(
                    "/usr/share/vulkan/icd.d/intel_icd.json",
                    "libvulkan_intel.so",
                ),
                manifest(
                    "/usr/share/vulkan/icd.d/intel_hasvk_icd.json",
                    "libvulkan_intel_hasvk.so",
                ),
                manifest(
                    "/usr/share/vulkan/icd.d/nvidia_icd.json",
                    "libGLX_nvidia.so.0",
                ),
                manifest("/usr/share/vulkan/icd.d/lvp_icd.json", "libvulkan_lvp.so"),
            ];
            let egl = [
                manifest(
                    "/usr/share/glvnd/egl_vendor.d/10_nvidia.json",
                    "libEGL_nvidia.so.0",
                ),
                manifest(
                    "/usr/share/glvnd/egl_vendor.d/50_mesa.json",
                    "libEGL_mesa.so.0",
                ),
            ];
            let drivers = "/usr/share/vulkan/icd.d/intel_icd.json:\
                           /usr/share/vulkan/icd.d/intel_hasvk_icd.json";
            assert_eq!(
                environment(&intel, Preference::Integrated, &vulkan, &egl),
                [
                    ("ZED_DEVICE_ID", "a7ab".to_owned()),
                    ("VK_DRIVER_FILES", drivers.to_owned()),
                    ("VK_ICD_FILENAMES", drivers.to_owned()),
                    (
                        "__EGL_VENDOR_LIBRARY_FILENAMES",
                        "/usr/share/glvnd/egl_vendor.d/50_mesa.json".to_owned()
                    ),
                ]
            );
            let nvidia = card("0000:01:00.0", NVIDIA, 0x2d98, false);
            assert_eq!(
                environment(&nvidia, Preference::Discrete, &vulkan, &egl),
                [("ZED_DEVICE_ID", "2d98".to_owned())]
            );
        }

        /// sysfs names such as `0000:01:00.0` can't be file names on Windows.
        #[cfg(unix)]
        #[test]
        fn reads_display_cards_from_sysfs() {
            let root = tempfile::tempdir().unwrap();
            let write = |slot: &str, class: &str, vendor: &str, device: &str| {
                let dir = root.path().join(slot);
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join("class"), class).unwrap();
                fs::write(dir.join("vendor"), vendor).unwrap();
                fs::write(dir.join("device"), device).unwrap();
            };
            write("0000:01:00.0", "0x030000\n", "0x10de\n", "0x2d98\n");
            write("0000:00:02.0", "0x030000\n", "0x8086\n", "0xa7ab\n");
            write("0000:00:14.0", "0x0c0330\n", "0x8086\n", "0x7ae0\n");
            fs::write(root.path().join("0000:00:02.0/boot_vga"), "1\n").unwrap();
            assert_eq!(
                cards(root.path()),
                [
                    card("0000:00:02.0", INTEL, 0xa7ab, true),
                    card("0000:01:00.0", NVIDIA, 0x2d98, false),
                ]
            );
        }

        #[test]
        fn auto_uses_integrated_on_battery_and_discrete_on_mains_when_available() {
            let intel = card("0000:00:02.0", INTEL, 0xa7ab, true);
            let nvidia = card("0000:01:00.0", NVIDIA, 0x2d98, false);
            let apu = card("0000:05:00.0", AMD, 0x1681, true);
            let both = [intel.clone(), nvidia.clone()];
            let desktop = PowerInfo {
                power: Power::Unknown,
                is_laptop: Some(false),
            };
            let unreadable = PowerInfo {
                power: Power::Unknown,
                is_laptop: None,
            };
            assert_eq!(
                effective(Preference::Auto, &both, laptop_power(Power::Mains), false),
                Preference::Discrete
            );
            assert_eq!(
                effective(Preference::Auto, &both, laptop_power(Power::Battery), false),
                Preference::Integrated
            );
            assert_eq!(
                effective(
                    Preference::Auto,
                    &both[..1],
                    laptop_power(Power::Battery),
                    false
                ),
                Preference::Integrated
            );
            // Laptop with unreadable mains keeps `auto`; unreadable power_supply keeps `auto`.
            assert_eq!(
                effective(Preference::Auto, &both, laptop_power(Power::Unknown), false),
                Preference::Auto
            );
            assert_eq!(
                effective(Preference::Auto, &both, unreadable, false),
                Preference::Auto
            );
            // Desktop with a discrete card picks discrete; without one picks integrated.
            assert_eq!(
                effective(Preference::Auto, &both, desktop, false),
                Preference::Discrete
            );
            assert_eq!(
                effective(
                    Preference::Auto,
                    &[intel.clone(), apu.clone()],
                    desktop,
                    false
                ),
                Preference::Integrated
            );
            // No discrete card on laptop mains picks integrated.
            assert_eq!(
                effective(
                    Preference::Auto,
                    &[intel.clone(), apu],
                    laptop_power(Power::Mains),
                    false
                ),
                Preference::Integrated
            );
            assert_eq!(
                effective(
                    Preference::Auto,
                    &both[..1],
                    laptop_power(Power::Mains),
                    false
                ),
                Preference::Integrated
            );
            // Already probed keeps `auto`.
            assert_eq!(
                effective(Preference::Auto, &both, laptop_power(Power::Mains), true),
                Preference::Auto
            );
            // An explicit choice is the user's and is never overridden.
            assert_eq!(
                effective(
                    Preference::Integrated,
                    &both,
                    laptop_power(Power::Mains),
                    false
                ),
                Preference::Integrated
            );
            assert_eq!(
                effective(
                    Preference::Discrete,
                    &both,
                    laptop_power(Power::Battery),
                    false
                ),
                Preference::Discrete
            );
        }

        #[test]
        fn reads_the_mains_reading_from_sysfs() {
            let root = tempfile::tempdir().unwrap();
            let supply = |name: &str, kind: &str, online: &str| {
                let dir = root.path().join(name);
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join("type"), kind).unwrap();
                fs::write(dir.join("online"), online).unwrap();
            };
            supply("AC", "Mains\n", "1\n");
            supply("ucsi", "USB\n", "0\n");
            assert_eq!(power_source(root.path()), Power::Mains);
            assert_eq!(
                power_info(root.path()),
                PowerInfo {
                    power: Power::Mains,
                    is_laptop: Some(false),
                }
            );
            fs::write(root.path().join("AC/online"), "0\n").unwrap();
            assert_eq!(power_source(root.path()), Power::Battery);
            // A battery supply marks the machine as a laptop.
            let only_battery = tempfile::tempdir().unwrap();
            fs::create_dir_all(only_battery.path().join("BAT0")).unwrap();
            fs::write(only_battery.path().join("BAT0/type"), "Battery\n").unwrap();
            assert_eq!(
                power_info(only_battery.path()),
                PowerInfo {
                    power: Power::Unknown,
                    is_laptop: Some(true),
                }
            );
            assert_eq!(
                power_info(&root.path().join("missing")),
                PowerInfo {
                    power: Power::Unknown,
                    is_laptop: None,
                }
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_exits_zero_for_a_valid_theme_and_one_otherwise() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            path
        };
        let args = parse_args(["--check".to_owned(), "x.toml".to_owned()].into_iter()).unwrap();
        assert_eq!(args.check, Some(PathBuf::from("x.toml")));
        assert!(USAGE.contains("--check FILE"));

        assert_eq!(check_theme(&write("good.toml", "name = 'Good'\n")), 0);
        // Low contrast is a warning with the ratio, never a failure.
        let dim = write("dim.toml", "[colors]\ntext = \"#2a2e40\"\n");
        let lines = theme::check_file(&dim).unwrap();
        assert!(
            lines.iter().any(|line| line
                .contains("dim.toml:2: warning: colors.text on colors.base")
                && line.contains(":1, below 4.5:1")),
            "{lines:?}"
        );
        assert_eq!(check_theme(&dim), 0);

        let typo = write("typo.toml", "name = 'T'\n[colors]\naccnet = \"#ff0000\"\n");
        let report = theme::check_file(&typo).unwrap_err();
        assert!(
            report.contains("typo.toml:3:1: error: colors.accnet: unknown field `accnet`"),
            "{report}"
        );
        assert!(report.contains("did you mean `accent`?"), "{report}");
        assert_eq!(check_theme(&typo), 1);
        assert_eq!(check_theme(&write("value.toml", "[sizes]\ntext = 0\n")), 1);
        assert_eq!(check_theme(&dir.path().join("missing.toml")), 1);
    }
}
