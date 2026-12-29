use crate::{
    autostart,
    daemon::{Daemon, Problem},
    link::{Check, Link},
};
use lan_mouse_ipc::{FrontendEvent, FrontendRequest, FrontendRequestWriter};
use std::{
    env,
    fs::{self, File, OpenOptions},
    io,
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tao::{
    event::{Event, StartCause},
    event_loop::{ControlFlow, EventLoop, EventLoopBuilder, EventLoopProxy},
};
use tray_icon::{
    Icon, TrayIcon, TrayIconBuilder,
    menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem},
};

const TICK: Duration = Duration::from_millis(500);
const CHECK_INTERVAL: Duration = Duration::from_secs(2);

enum UserEvent {
    Menu(MenuEvent),
    /// connected to the daemon with this number
    Connected(u32, FrontendRequestWriter),
    Daemon(u32, Box<FrontendEvent>),
}

pub fn run() {
    #[cfg(windows)]
    if !is_first_instance() {
        return;
    }

    #[allow(unused_mut)]
    let mut event_loop: EventLoop<UserEvent> = EventLoopBuilder::with_user_event().build();
    #[cfg(target_os = "macos")]
    {
        use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
        // not in the Dock
        event_loop.set_activation_policy(ActivationPolicy::Accessory);
    }

    let proxy = event_loop.create_proxy();
    MenuEvent::set_event_handler(Some(Arc::new(move |event| {
        let _ = proxy.send_event(UserEvent::Menu(event));
    })));

    let log = open_log();
    let mut daemon = Daemon::new(move || daemon_command(log.as_ref().ok()));
    let mut started = 0;
    // number of the running daemon or 0, to ignore what is left of previous ones
    let current = Arc::new(AtomicU32::new(0));
    let mut connection: Option<FrontendRequestWriter> = None;
    let mut link = Link::new();
    let mut checked = Instant::now();
    let mut quitting = false;

    let proxy = event_loop.create_proxy();
    let mut ui = None;
    event_loop.run(move |event, _, control_flow| {
        if let Event::NewEvents(StartCause::Init) = event {
            // macOS needs a running event loop for this
            ui = Some(Ui::new());
            #[cfg(target_os = "macos")]
            if input_capture::missing_permission().is_some() {
                input_capture::prompt_for_permissions();
            }
        }
        let Some(ui) = &mut ui else { return };

        match event {
            Event::UserEvent(UserEvent::Connected(id, writer)) => {
                if id == current.load(Ordering::Relaxed) {
                    connection = Some(writer);
                    daemon.is_up();
                }
            }
            Event::UserEvent(UserEvent::Daemon(id, event)) => {
                if id == current.load(Ordering::Relaxed) {
                    link.update(*event);
                }
            }
            Event::UserEvent(UserEvent::Menu(event)) => {
                if event.id == ui.toggle.id() {
                    if !quitting {
                        daemon.set_wanted(!daemon.wanted());
                    }
                } else if event.id == ui.autostart.id() {
                    ui.set_autostart();
                } else if event.id == ui.quit.id() {
                    quitting = true;
                    daemon.set_wanted(false);
                } else if event.id == ui.status.id() {
                    #[cfg(target_os = "macos")]
                    open_permission_settings();
                }
            }
            _ => {}
        }

        let now = Instant::now();
        if daemon.tick(now, lan_mouse_ipc::is_service_running) {
            started += 1;
            current.store(started, Ordering::Relaxed);
            connection = None;
            link = Link::new();
            checked = now;
            connect(started, current.clone(), proxy.clone());
        }
        if !daemon.running() {
            current.store(0, Ordering::Relaxed);
        } else if now.duration_since(checked) >= CHECK_INTERVAL {
            checked = now;
            match link.check() {
                Check::Ask => {
                    if let Some(writer) = &mut connection {
                        let _ = writer.request(FrontendRequest::Enumerate());
                    }
                }
                Check::Wait => {}
                Check::Restart => daemon.restart(now),
            }
        }

        ui.show(&daemon, &link);
        *control_flow = if quitting && !daemon.running() {
            ControlFlow::Exit
        } else {
            ControlFlow::WaitUntil(now + TICK)
        };
    });
}

/// Connects to the daemon that was just started and forwards what it reports.
fn connect(id: u32, current: Arc<AtomicU32>, proxy: EventLoopProxy<UserEvent>) {
    thread::spawn(move || {
        let (mut reader, writer) = loop {
            if current.load(Ordering::Relaxed) != id {
                return;
            }
            match lan_mouse_ipc::try_connect() {
                Ok(connection) => break connection,
                Err(_) => thread::sleep(Duration::from_millis(50)),
            }
        };
        let _ = proxy.send_event(UserEvent::Connected(id, writer));
        // until the daemon exits
        while let Some(event) = reader.next_event() {
            match event {
                Ok(event) => {
                    let _ = proxy.send_event(UserEvent::Daemon(id, Box::new(event)));
                }
                Err(lan_mouse_ipc::IpcError::Json(_)) => {}
                Err(_) => break,
            }
        }
    });
}

fn daemon_command(log: Option<&File>) -> Command {
    let dir = env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.to_owned()))
        .unwrap_or_default();
    let mut command = Command::new(dir.join(format!("lan-mouse{}", env::consts::EXE_SUFFIX)));
    let config = dir.join("config.toml");
    if config.exists() {
        command.arg("--config").arg(config);
    }
    command
        .args(["--exit-on-eof", "daemon"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(match log.map(File::try_clone) {
            Some(Ok(log)) => log.into(),
            _ => Stdio::null(),
        });
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(windows::Win32::System::Threading::CREATE_NO_WINDOW.0);
    }
    command
}

/// One log per start of the app, next to the one of the previous start.
fn open_log() -> io::Result<File> {
    #[cfg(target_os = "macos")]
    let dir = env::var_os("HOME").map(|home| PathBuf::from(home).join("Library/Logs/Lan Mouse"));
    #[cfg(windows)]
    let dir = env::var_os("LOCALAPPDATA").map(|dir| PathBuf::from(dir).join("lan-mouse/logs"));
    let dir = dir.ok_or(io::ErrorKind::NotFound)?;
    fs::create_dir_all(&dir)?;
    let path = dir.join("registro.txt");
    let _ = fs::rename(&path, dir.join("registro-anterior.txt"));
    OpenOptions::new().create(true).append(true).open(path)
}

#[cfg(target_os = "macos")]
fn open_permission_settings() {
    if let Some(page) = input_capture::missing_permission() {
        let url = format!("x-apple.systempreferences:com.apple.preference.security?{page}");
        let _ = Command::new("open").arg(url).status();
    }
}

/// Two icons that both turn the same daemon on and off would be confusing. On
/// macOS the system itself does not start an app twice.
#[cfg(windows)]
fn is_first_instance() -> bool {
    use windows::{
        Win32::{
            Foundation::{ERROR_ALREADY_EXISTS, GetLastError},
            System::Threading::CreateMutexW,
        },
        core::w,
    };
    // the handle stays open until the process exits
    let mutex = unsafe { CreateMutexW(None, false, w!("lan-mouse-tray")) };
    mutex.is_ok() && unsafe { GetLastError() } != ERROR_ALREADY_EXISTS
}

struct Ui {
    status: MenuItem,
    toggle: MenuItem,
    autostart: CheckMenuItem,
    quit: MenuItem,
    tray: TrayIcon,
    shown: Option<(bool, &'static str)>,
}

impl Ui {
    fn new() -> Self {
        let status = MenuItem::new("", false, None);
        let toggle = MenuItem::new("", true, None);
        let autostart = CheckMenuItem::new(
            "Abrir junto com o computador",
            true,
            autostart::enabled(),
            None,
        );
        let quit = MenuItem::new("Sair", true, None);
        let menu = Menu::with_items(&[
            &status,
            &toggle,
            &PredefinedMenuItem::separator(),
            &autostart,
            &PredefinedMenuItem::separator(),
            &quit,
        ])
        .expect("menu");
        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .build()
            .expect("tray icon");
        Self {
            status,
            toggle,
            autostart,
            quit,
            tray,
            shown: None,
        }
    }

    fn show(&mut self, daemon: &Daemon, link: &Link) {
        let on = daemon.wanted();
        let status = match daemon.problem() {
            Some(Problem::PermissionMissing) => "Falta permissão. Abrir Ajustes…",
            Some(Problem::RunsElsewhere) => "O Lan Mouse já está aberto em outra janela",
            Some(Problem::Exited) => "Parou sozinho. Tentando de novo…",
            None if !on && daemon.running() => "Desligando…",
            None if !on => "Desligado",
            None if !link.ready() => "Ligado: iniciando…",
            None if link.connected() => "Ligado: conectado",
            None => "Ligado: esperando o outro computador",
        };
        if self.shown == Some((on, status)) {
            return;
        }
        self.shown = Some((on, status));
        self.status.set_text(status);
        self.status
            .set_enabled(daemon.problem() == Some(Problem::PermissionMissing));
        self.toggle.set_text(if on { "Desligar" } else { "Ligar" });
        let _ = self.tray.set_tooltip(Some(format!("Lan Mouse\n{status}")));
        #[cfg(target_os = "macos")]
        let _ = self.tray.set_icon_templated(Some(icon(on)));
        #[cfg(windows)]
        let _ = self.tray.set_icon(Some(icon(on)));
    }

    fn set_autostart(&self) {
        // the menu has already changed the check mark
        if let Err(e) = autostart::set(self.autostart.is_checked()) {
            self.status.set_text(format!("Não deu: {e}"));
        }
        self.autostart.set_checked(autostart::enabled());
    }
}

/// From the app icon, as RGBA: a template image for the macOS menu bar, which
/// fades items that are off, and a button that loses its color on Windows.
fn icon(on: bool) -> Icon {
    #[cfg(target_os = "macos")]
    let (on_rgba, off_rgba, size) = (
        include_bytes!("../icons/macos-on.rgba"),
        include_bytes!("../icons/macos-off.rgba"),
        44,
    );
    #[cfg(windows)]
    let (on_rgba, off_rgba, size) = (
        include_bytes!("../icons/windows-on.rgba"),
        include_bytes!("../icons/windows-off.rgba"),
        32,
    );
    let rgba = if on { on_rgba } else { off_rgba };
    Icon::from_rgba(rgba.to_vec(), size, size).expect("icon size")
}
