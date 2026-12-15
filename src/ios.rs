//! The iPhone over USB: one CoreDevice tunnel, kept open between requests.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use ictl_device::hid::ascii_to_usage;
use ictl_device::{AppInfo, Button, Device, DeviceError, HidSession, LOW_BANDWIDTH_BITRATE, Rotation, ScreenSize, Tunnel};
use tokio::time::sleep;

use crate::phone::{Result, note_failure};
use crate::screen::{Frame, Screen};

const AX_WAIT: Duration = Duration::from_secs(5);
const WAKE_EVERY: Duration = Duration::from_secs(8);
/// A touch session left alone for long can be dead without a sign.
const HID_STALE: Duration = Duration::from_secs(120);
/// axauditd is ended at most once in this long: a phone it does not help is reported, not hammered.
const AX_RESTART_EVERY: Duration = Duration::from_secs(60);

/// The first iOS whose iPhones offer the accessibility service anytap reads the screen through (remoteAXService, the
/// one Xcode's Device Hub reads; seen on iOS 26.2). iOS 17 to 25 go through the XCUITest runner (runner.rs), when
/// Xcode is on the Mac.
pub const NATIVE_IOS: u32 = 26;
/// The first iOS that takes touches and keys from a Mac (CoreDevice's HID services). The developer disk image lists
/// them for iOS 26 too, which refuses them: «Remote control requires iOS 27.0 or later on this device» (error 9021).
pub const TOUCH_IOS: u32 = 27;
/// How the helper says the iPhone has not got the accessibility service; the command then uses the runner.
pub const NO_NATIVE: &str = "no accessibility service";
/// What apps are launched through.
const APP_SERVICE: &str = "com.apple.coredevice.appservice";
/// How a step says the iPhone has not got the service it needs.
pub const NOT_OFFERED: &str = "is not available on this iPhone: it offers no ";

/// Whether the iPhone offers what anytap reads the screen through.
fn native(tunnel: &Tunnel) -> bool {
    tunnel.ax_supported()
}

/// The accessibility actions (AXPTranslatorRequest's `actionType`, as macOS's AccessibilityPlatformTranslation
/// names them) and the request that performs one, or sets an attribute.
mod axp {
    pub const DECREMENT: i64 = 1;
    pub const ESCAPE: i64 = 2;
    pub const INCREMENT: i64 = 3;
    pub const PRESS: i64 = 5;
    pub const SCROLL_DOWN_BY_PAGE: i64 = 6;
    pub const SCROLL_LEFT_BY_PAGE: i64 = 7;
    pub const SCROLL_RIGHT_BY_PAGE: i64 = 8;
    pub const SCROLL_UP_BY_PAGE: i64 = 12;
    pub const SHOW_CONTEXT_MENU: i64 = 13;
    pub const ACTION_REQUEST: i64 = 7;
    pub const SET_ATTRIBUTE: i64 = 8;
    pub const VALUE: i64 = 53;
}

/// What "this needs touch" says on iOS 26.
fn untouchable(what: &str) -> String {
    note_failure();
    format!(
        "{what} is not available on iOS before {TOUCH_IOS}: anytap acts there through accessibility (tap, scroll, \
         type, back, long press); `anytap runner` (Xcode) does the rest"
    )
}

/// An element of the last read, where it is on the screen, for acting on it without touch.
#[derive(Clone)]
struct Target {
    object: ictl_ax::ObjectRef,
    frame: Frame,
    xc_type: i64,
    value: String,
    placeholder: String,
    focused: bool,
}

impl Target {
    /// XCUIElementType: a search field, text field, secure text field or text view.
    fn text_field(&self) -> bool {
        matches!(self.xc_type, 45 | 49 | 50 | 51)
    }

    /// What it holds: nothing when it shows its placeholder.
    fn text(&self) -> &str {
        if self.value == self.placeholder { "" } else { &self.value }
    }
}

/// The smallest element at `p`.
fn target_at(targets: &[Target], (x, y): (f64, f64)) -> Option<&Target> {
    let inside = |f: &Frame| x >= f.x && x <= f.x + f.w && y >= f.y && y <= f.y + f.h;
    targets.iter().filter(|t| inside(&t.frame)).min_by(|a, b| (a.frame.w * a.frame.h).total_cmp(&(b.frame.w * b.frame.h)))
}

pub struct Iphone {
    device: Device,
    tunnel: Option<Tunnel>,
    apps: Vec<AppInfo>,
    web: HashMap<i64, bool>,
    bounds: Frame,
    ax_restarted: Option<Instant>,
    woken: Option<Instant>,
    log: Option<std::path::PathBuf>,
    /// What copies the app's output to `log`.
    logging: Vec<tokio::task::JoinHandle<()>>,
    /// iOS 26: no touch, only accessibility actions on the elements of the last read.
    touchless: bool,
    targets: Vec<Target>,
    /// The field last pressed, which has the keyboard when the read does not say.
    field: Option<Target>,
    /// Command-A came: the next delete empties the field.
    selected_all: bool,
    /// The location simulated, set again on a new tunnel: the old one took it along.
    location: Option<(f64, f64)>,
    /// The orientation was changed: a flow puts the phone back upright at its end.
    pub turned: bool,
}

/// A service the tunnel did not list when it opened: a newer tunnel may have it (see [`Iphone::settled`]).
fn unlisted<T>(r: &std::result::Result<T, DeviceError>) -> bool {
    matches!(r, Err(DeviceError::Idevice(m)) if m.contains("service not found"))
}

/// What went wrong, and what to do about it.
fn explain(e: &DeviceError) -> String {
    note_failure();
    match e {
        DeviceError::PasswordProtected => "the iPhone is locked: unlock it and retry".into(),
        DeviceError::NotConnected => "the iPhone is not connected over USB".into(),
        e => e.to_string(),
    }
}

impl Iphone {
    pub async fn open(udid: &str) -> Result<Self> {
        let device = Device::find(Some(udid)).await.map_err(|e| explain(&e))?;
        let mut phone = Iphone {
            device,
            tunnel: None,
            apps: Vec::new(),
            web: HashMap::new(),
            bounds: Frame::default(),
            ax_restarted: None,
            woken: None,
            log: None,
            logging: Vec::new(),
            touchless: false,
            targets: Vec::new(),
            field: None,
            selected_all: false,
            location: None,
            turned: false,
        };
        let info = phone.device.info().await.map_err(|e| explain(&e))?;
        phone.touchless = (1..TOUCH_IOS).contains(&info.major_version());
        if !native(phone.tunnel().await?) {
            if info.major_version() >= NATIVE_IOS {
                phone.mount().await?;
                if phone.settled().await? {
                    return Ok(phone);
                }
            }
            phone.close().await;
            return Err(format!("{NO_NATIVE} on iOS {}", info.product_version));
        }
        Ok(phone)
    }

    /// Right after the image is mounted, the iPhone lists its services one by one: a tunnel opened then may have
    /// the accessibility service and not yet the one apps are launched through, and keeps failing with "service not
    /// found" (measured on iOS 26.2). Opens tunnels until one has both, for up to ten seconds; whether it has the
    /// accessibility service.
    async fn settled(&mut self) -> Result<bool> {
        for _ in 0..20 {
            let t = self.tunnel().await?;
            if native(t) && t.has_service(APP_SERVICE) {
                return Ok(true);
            }
            self.close().await;
            sleep(Duration::from_millis(500)).await;
        }
        Ok(native(self.tunnel().await?))
    }

    /// The image comes with anytap. A newer one is kept on this Mac: an iPhone loses it when it restarts.
    async fn mount_image(&mut self) -> std::result::Result<(), DeviceError> {
        use ictl_device::ddi::{DEFAULT_BASE_URL, FILES, cache_complete, ensure_cache};
        let kept = crate::cli::home().join(".local/share/anytap/ddi");
        let bundled = crate::cli::package().map(|p| p.join("ddi")).ok();
        for dir in [Some(kept.clone()), bundled].into_iter().flatten().filter(|d| cache_complete(d, &FILES)) {
            if let Ok(tunnel) = self.tunnel().await {
                match tunnel.mount_ddi(&dir).await {
                    Ok(_) => return Ok(()),
                    // Another image would not help.
                    Err(e @ (DeviceError::PasswordProtected | DeviceError::NotConnected)) => return Err(e),
                    Err(_) => {}
                }
            }
            // A newer iOS may want a newer image.
            self.close().await;
        }
        println!("DOWNLOADING the developer disk image");
        // A folder of its own until it is complete: another iPhone's helper may be downloading too.
        let new = kept.with_extension(std::process::id().to_string());
        let mounted = match ensure_cache(&new, DEFAULT_BASE_URL, &FILES).await {
            Ok(path) => match self.tunnel().await {
                Ok(tunnel) => tunnel.mount_ddi(&path).await.map(|_| ()),
                Err(e) => Err(DeviceError::Download(e)),
            },
            Err(e) => Err(e),
        };
        if mounted.is_ok() {
            let _ = std::fs::remove_dir_all(&kept);
            let _ = std::fs::rename(&new, &kept);
        }
        let _ = std::fs::remove_dir_all(&new);
        mounted
    }

    /// Mounts the developer disk image, which Xcode mounts on a Mac that has it. The image is Apple's, signed for
    /// this iPhone by Apple's server, which the iPhone checks; its copy comes from the mirror pymobiledevice3 uses.
    async fn mount(&mut self) -> Result<()> {
        if !self.device.developer_mode_enabled().await.unwrap_or(true) {
            // Makes the switch appear in Settings; only its owner can turn it on.
            let _ = self.device.reveal_developer_mode().await;
            self.close().await;
            return Err("Developer Mode is off: Settings › Privacy & Security › Developer Mode, then restart the iPhone".into());
        }
        let failed = |e: DeviceError| format!("the developer disk image could not be mounted: {}", explain(&e));
        if self.tunnel().await?.ddi_mounted().await.map_err(failed)?.is_none() {
            let mounted = self.mount_image().await;
            if let Err(e) = mounted {
                self.close().await;
                return Err(failed(e));
            }
        }
        // A tunnel lists the services there were when it opened.
        self.close().await;
        Ok(())
    }

    /// Must run before the process ends: an open HID session keeps the phone awake with its icon showing.
    pub async fn close(&mut self) {
        // Upright again, as a phone is left; the tunnel's end gives it its own location back.
        if self.turned && self.tunnel.is_some() {
            let _ = self.orient("portrait").await;
        }
        if let Some(t) = self.tunnel.take() {
            t.close().await;
        }
    }

    async fn tunnel(&mut self) -> Result<&mut Tunnel> {
        if self.tunnel.is_none() {
            // A replugged iPhone has a new usbmuxd number, which the old handle does not reach.
            self.device = Device::find(Some(&self.device.udid)).await.map_err(|e| explain(&e))?;
            self.tunnel = Some(self.device.open_tunnel().await.map_err(|e| explain(&e))?);
            if let Some((latitude, longitude)) = self.location {
                let t = self.tunnel.as_mut().expect("just opened");
                t.simulate_location(latitude, longitude).await.map_err(|e| format!("the simulated location could not be set again: {}", explain(&e)))?;
            }
        }
        Ok(self.tunnel.as_mut().expect("just opened"))
    }

    /// Before a request: forgets how the screen was turned, and drops a tunnel that no longer answers (the cable
    /// was replugged), so that the request's first launch does not fail on it.
    pub async fn refresh(&mut self) {
        self.bounds = Frame::default();
        if let Some(t) = self.tunnel.as_mut()
            && t.ax_frontmost_pid(AX_WAIT).await.is_err()
        {
            self.close().await;
        }
        if self.woken.is_some_and(|t| t.elapsed() > HID_STALE)
            && let Some(t) = self.tunnel.as_mut()
        {
            t.close_hid().await;
        }
    }

    /// The touch session shows the screen to this Mac, and an iPhone does not turn off a screen that is shown.
    pub async fn keep_awake(&mut self) {
        if self.touchless {
            return;
        }
        if self.woken.is_none_or(|t| t.elapsed() > WAKE_EVERY) {
            self.woken = Some(Instant::now());
            let _ = self.hid().await;
        }
    }

    /// Runs a read that may be repeated: once more on a new tunnel when the old one is dead.
    async fn processes(&mut self) -> Result<Vec<(u64, String)>> {
        match self.tunnel().await?.processes().await {
            Ok(list) => Ok(list),
            Err(_) => {
                self.close().await;
                self.tunnel().await?.processes().await.map_err(|e| explain(&e))
            }
        }
    }

    pub async fn read(&mut self) -> Result<Screen> {
        let mut rebuilt = false;
        let s = loop {
            match self.tunnel().await?.ax_screen(AX_WAIT, true).await {
                Ok(s) => break s,
                Err(e @ DeviceError::AxUnanswered(_)) => {
                    if self.ax_restarted.is_some_and(|t| t.elapsed() < AX_RESTART_EVERY) {
                        return Err(format!("reading the screen failed: {}", explain(&e)));
                    }
                    self.ax_restarted = Some(Instant::now());
                    self.tunnel().await?.restart_ax_daemon().await.map_err(|e| explain(&e))?;
                }
                Err(e) if rebuilt => return Err(format!("reading the screen failed: {}", explain(&e))),
                Err(_) => {
                    rebuilt = true;
                    self.close().await;
                }
            }
        };
        let pids: HashSet<i64> = s.app.iter().map(ictl_ax::Element::pid).filter(|p| *p != s.app_pid).collect();
        if pids.iter().any(|p| !self.web.contains_key(p)) {
            let running: HashMap<i64, String> =
                self.processes().await?.into_iter().map(|(p, exe)| (p as i64, exe)).collect();
            self.web = pids
                .iter()
                .map(|p| (*p, running.get(p).is_some_and(|exe| exe.contains("com.apple.WebKit.WebContent"))))
                .collect();
        }
        let web = pids.into_iter().filter(|p| self.web.get(p) == Some(&true)).collect();
        // What accessibility actions (a press without touch, a slider's step) are sent to.
        {
            let places = ictl_ax::node::placed(&s.app, &web);
            let app = s.app.iter().zip(places);
            let overlays = s.overlays.iter().map(|e| (e, e.frame));
            self.targets = app
                .chain(overlays)
                .filter(|(e, _)| e.is_element || e.parent.is_none())
                .filter_map(|(e, place)| {
                    let (x, y, w, h) = place?;
                    Some(Target {
                        object: e.object?,
                        frame: Frame { x, y, w, h },
                        xc_type: e.xc_type,
                        value: e.value.clone(),
                        placeholder: e.placeholder.clone(),
                        focused: e.focused,
                    })
                })
                .collect();
        }
        let mut screen = Screen::new(&s.app, &s.overlays, &web, s.springboard_front);
        // A locked iPhone reads as the app's element alone.
        screen.complete = s.app_complete && s.overlays_complete && s.app.len() > 1;
        if screen.bounds.w > 1.0 && screen.bounds.h > 1.0 {
            self.bounds = screen.bounds;
        }
        Ok(screen)
    }

    /// The touch and key session, for the screen as it is turned now.
    async fn hid(&mut self) -> Result<&mut HidSession> {
        if self.bounds.w < 1.0 {
            self.read().await?;
        }
        let size = ScreenSize { width: self.bounds.w, height: self.bounds.h };
        let rotation = if size.width > size.height {
            self.device.interface_rotation().await.map_err(|e| explain(&e))?.unwrap_or(Rotation::TopToLeft)
        } else {
            Rotation::Portrait
        };
        let t = self.tunnel().await?;
        // Touches go nowhere, without an error, once the screen stream behind the session has ended.
        if t.open_hid().is_some_and(|h| h.screen_feed().is_none_or(|f| f.subscribe().is_none())) {
            t.close_hid().await;
        }
        // The lowest bitrate: the video is only what makes the iPhone take touches.
        let h = t.hid(size, LOW_BANDWIDTH_BITRATE).await.map_err(|e| format!("touch is not available: {}", explain(&e)))?;
        h.rotation = rotation;
        Ok(h)
    }

    /// A touch that failed may have arrived: it is reported, never repeated, and the next one gets a new session.
    async fn touched(&mut self, r: std::result::Result<(), DeviceError>) -> Result<()> {
        if let Err(e) = r {
            if !matches!(e, DeviceError::InvalidInput(_)) {
                self.close().await;
            }
            return Err(explain(&e));
        }
        Ok(())
    }

    /// iOS 26: performs `action` on the element at `p` in the last read.
    async fn act(&mut self, p: (f64, f64), action: i64) -> Result<()> {
        if self.targets.is_empty() {
            self.read().await?;
        }
        let t = target_at(&self.targets, p).cloned().ok_or_else(|| {
            note_failure();
            format!("nothing at ({:.0}, {:.0}) to act on: without touch anytap acts only on elements", p.0, p.1)
        })?;
        self.perform(&t, action).await?;
        if action == axp::PRESS && t.text_field() {
            self.field = Some(t);
        }
        // What the screen shows now is another read's.
        self.targets.clear();
        Ok(())
    }

    async fn perform(&mut self, t: &Target, action: i64) -> Result<()> {
        let ax = self.tunnel().await?.ax().await.map_err(|e| explain(&e))?;
        let r = ax.action_request(axp::ACTION_REQUEST, 0, action, Some(t.object), &[]).await;
        r.map(|_| ()).map_err(|e| {
            note_failure();
            format!("the accessibility action failed: {e}")
        })
    }

    /// iOS 26: the field with the keyboard: the focused one, or the one last pressed.
    async fn focused_field(&mut self) -> Result<Target> {
        self.read().await?;
        let focused = self.targets.iter().find(|t| t.focused && t.text_field()).cloned();
        let pressed = self.field.as_ref().and_then(|f| self.targets.iter().find(|t| t.object == f.object).cloned());
        focused.or(pressed).ok_or_else(|| {
            note_failure();
            "no text field has the keyboard: tap one first".into()
        })
    }

    async fn set_text(&mut self, t: &Target, text: &str) -> Result<()> {
        let ax = self.tunnel().await?.ax().await.map_err(|e| explain(&e))?;
        let value = [("value", ictl_ax::archive::Param::Str(text.to_owned()))];
        let r = ax.action_request(axp::SET_ATTRIBUTE, axp::VALUE, 0, Some(t.object), &value).await;
        self.targets.clear();
        r.map(|_| ()).map_err(|e| {
            note_failure();
            format!("the text could not be set: {e}")
        })
    }

    pub async fn tap(&mut self, (x, y): (f64, f64)) -> Result<()> {
        if self.touchless {
            return self.act((x, y), axp::PRESS).await;
        }
        let r = self.hid().await?.tap(x, y).await;
        self.touched(r).await
    }

    pub async fn double_tap(&mut self, (x, y): (f64, f64)) -> Result<()> {
        if self.touchless {
            return Err(untouchable("double_tap"));
        }
        let h = self.hid().await?;
        let mut r = h.tap(x, y).await;
        if r.is_ok() {
            sleep(Duration::from_millis(80)).await;
            r = h.tap(x, y).await;
        }
        self.touched(r).await
    }

    pub async fn long_press(&mut self, (x, y): (f64, f64), seconds: f64) -> Result<()> {
        if self.touchless {
            // An element's context menu: what a long press shows.
            return self.act((x, y), axp::SHOW_CONTEXT_MENU).await;
        }
        let r = self.hid().await?.long_press(x, y, seconds).await;
        self.touched(r).await
    }

    pub async fn drag(&mut self, from: (f64, f64), to: (f64, f64), hold: f64, seconds: f64) -> Result<()> {
        if self.touchless {
            return self.scroll(from, to, hold).await;
        }
        let h = self.hid().await?;
        let r = if hold > 0.0 { h.held_drag(from, to, hold, seconds).await } else { h.drag(from, to, seconds).await };
        self.touched(r).await
    }

    /// iOS 26: a swipe as the page scroll it means (the list under `from` moves a page), or Back for a swipe from
    /// the left edge.
    async fn scroll(&mut self, from: (f64, f64), to: (f64, f64), hold: f64) -> Result<()> {
        let (dx, dy) = (to.0 - from.0, to.1 - from.1);
        if hold > 0.0 {
            return Err(untouchable("a held drag"));
        }
        let action = if dx.abs() > dy.abs() {
            if from.0 < 30.0 && dx > 0.0 {
                axp::ESCAPE
            } else if dx < 0.0 {
                axp::SCROLL_RIGHT_BY_PAGE
            } else {
                axp::SCROLL_LEFT_BY_PAGE
            }
        } else if dy < 0.0 {
            axp::SCROLL_DOWN_BY_PAGE
        } else {
            axp::SCROLL_UP_BY_PAGE
        };
        if action != axp::ESCAPE {
            return self.act(from, action).await;
        }
        // Back: the escape of what is on screen, which a navigation bar's back button answers. A screen still
        // sliding in takes none (measured on iOS 26.2).
        sleep(Duration::from_millis(500)).await;
        self.read().await?;
        if self.targets.is_empty() {
            self.read().await?;
        }
        let first = self.targets.iter().skip(1).find(|t| t.frame.y < 140.0).or(self.targets.first()).cloned();
        let t = first.ok_or_else(|| untouchable("back on an empty screen"))?;
        self.perform(&t, action).await?;
        self.targets.clear();
        Ok(())
    }

    pub async fn type_text(&mut self, text: &str) -> Result<()> {
        if self.touchless {
            let field = self.focused_field().await?;
            let typed = format!("{}{text}", field.text());
            return self.set_text(&field, &typed).await;
        }
        if let Some(c) = text.chars().find(|c| ascii_to_usage(*c).is_none()) {
            return Err(format!("'{c}' cannot be typed on an iPhone yet: only what a US keyboard has"));
        }
        let r = self.hid().await?.type_ascii(text).await;
        self.touched(r).await
    }

    pub async fn start_log(&mut self, to: Option<std::path::PathBuf>) -> Result<()> {
        self.stop_logging();
        if let Some(path) = &to {
            std::fs::write(path, "").map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        }
        self.log = to;
        Ok(())
    }

    pub async fn end_log(&mut self, _app: &str) -> Result<()> {
        // What the app printed last is still on its way.
        sleep(Duration::from_millis(500)).await;
        self.log = None;
        self.stop_logging();
        Ok(())
    }

    fn stop_logging(&mut self) {
        for task in self.logging.drain(..) {
            task.abort();
        }
    }

    /// Copies what process `pid` prints and logs.
    async fn keep_log(&mut self, path: std::path::PathBuf, pid: u64, mut output: Box<dyn idevice::ReadWrite>) -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let file = || async {
            let opened = tokio::fs::OpenOptions::new().append(true).open(&path).await;
            opened.map_err(|e| format!("cannot write {}: {e}", path.display()))
        };
        let (mut printed, mut logged) = (file().await?, file().await?);
        self.logging.push(tokio::spawn(async move {
            let mut chunk = [0; 8192];
            while let Ok(n) = output.read(&mut chunk).await {
                if n == 0 || printed.write_all(&chunk[..n]).await.is_err() || printed.flush().await.is_err() {
                    break;
                }
            }
        }));
        let mut stream = self.device.log_stream().await.map_err(|e| explain(&e))?;
        self.logging.push(tokio::spawn(async move {
            while let Ok(e) = stream.next().await {
                if u64::from(e.pid) == pid
                    && (logged.write_all(format!("{}\n", e.message).as_bytes()).await.is_err() || logged.flush().await.is_err())
                {
                    break;
                }
            }
        }));
        Ok(())
    }

    pub async fn key(&mut self, usage: u64, modifiers: &[u64]) -> Result<()> {
        if self.touchless {
            return self.touchless_key(usage, modifiers).await;
        }
        let r = self.hid().await?.key(usage, modifiers).await;
        self.touched(r).await
    }

    /// iOS 26: Command-A and Delete on the field with the keyboard (what clearing a field sends); no other key.
    async fn touchless_key(&mut self, usage: u64, modifiers: &[u64]) -> Result<()> {
        const DELETE: u64 = 0x2A;
        const A: u64 = 0x04;
        const COMMAND: u64 = 0xE3;
        match (usage, modifiers) {
            (A, [COMMAND]) => {
                self.selected_all = true;
                Ok(())
            }
            (DELETE, []) => {
                let field = self.focused_field().await?;
                let mut text = field.text().to_owned();
                if std::mem::take(&mut self.selected_all) {
                    text.clear();
                } else {
                    text.pop();
                }
                self.set_text(&field, &text).await
            }
            _ => Err(untouchable("a key")),
        }
    }

    pub async fn press(&mut self, button: Button) -> Result<()> {
        if self.touchless {
            return Err(untouchable(&format!("the {button:?} button")));
        }
        let r = self.hid().await?.press(button).await;
        self.touched(r).await
    }

    // MARK: - What Xcode's Device Hub sets, through the same services

    /// The tunnel, when the iPhone offers `service`; else why `what` cannot run here.
    async fn offering(&mut self, service: &str, what: &str) -> Result<&mut Tunnel> {
        if !self.tunnel().await?.has_service(service) {
            note_failure();
            return Err(format!("{what} {}{service}", crate::ios::NOT_OFFERED));
        }
        self.tunnel().await
    }

    /// Several fingers at once (iOS 27): each moves from its first point to its second over `seconds`.
    pub async fn fingers(&mut self, paths: &[((f64, f64), (f64, f64))], seconds: f64) -> Result<()> {
        if self.touchless {
            return Err(untouchable("a gesture with two fingers"));
        }
        let r = self.hid().await?.fingers(paths, seconds).await;
        self.touched(r).await
    }

    /// One step of the slider or picker wheel at `p` (iOS 26 and 27: an accessibility action, as VoiceOver's swipe
    /// up or down sends): `up` raises a slider and moves a wheel to its next row.
    pub async fn step(&mut self, p: (f64, f64), up: bool) -> Result<()> {
        self.read().await?;
        self.act(p, if up { axp::INCREMENT } else { axp::DECREMENT }).await
    }

    /// Turns the phone until it is held `wanted` way (portrait, portrait_upside_down, landscape_left or
    /// landscape_right, as `UIDeviceOrientation` names them); whether Orientation Lock keeps the screen upright.
    pub async fn orient(&mut self, wanted: &str) -> Result<bool> {
        let wire = match wanted {
            "portrait" => "portrait",
            "portrait_upside_down" => "portraitUpsideDown",
            "landscape_left" => "landscapeLeft",
            "landscape_right" => "landscapeRight",
            _ => return Err("orientation value must be portrait, portrait_upside_down, landscape_left or landscape_right".into()),
        };
        let t = self.offering(ictl_device::controls::ORIENTATION_SERVICE, "orientation").await?;
        let mut locked = false;
        let mut reached = false;
        let mut said = String::new();
        // A turn reports where it left the phone: at most three more reach any side.
        for _ in 0..4 {
            let turned = t.rotate(false).await.map_err(|e| format!("the orientation could not be set: {}", explain(&e)))?;
            locked = turned.locked;
            said = turned.orientation;
            if said == wire {
                reached = true;
                break;
            }
        }
        // The screen's size and turn are read again before the next touch.
        self.bounds = Frame::default();
        self.targets.clear();
        if let Some(t) = self.tunnel.as_mut() {
            t.close_hid().await;
        }
        self.turned = wanted != "portrait";
        if !reached {
            note_failure();
            return Err(format!("the iPhone still reports {said} after four turns, not {wanted}"));
        }
        Ok(locked)
    }

    /// Light or dark for the whole phone.
    pub async fn set_dark(&mut self, dark: bool) -> Result<()> {
        let t = self.offering(ictl_device::controls::CONFIGURATION_SERVICE, "set_appearance").await?;
        t.set_dark(dark).await.map_err(|e| format!("the appearance could not be set: {}", explain(&e)))
    }

    pub async fn clipboard(&mut self) -> Result<String> {
        let t = self.offering(ictl_device::controls::PASTEBOARD_SERVICE, "assert_clipboard").await?;
        let text = t.pasteboard_text().await.map_err(|e| format!("the pasteboard could not be read: {}", explain(&e)))?;
        Ok(text.unwrap_or_default())
    }

    pub async fn set_clipboard(&mut self, text: &str) -> Result<()> {
        let t = self.offering(ictl_device::controls::PASTEBOARD_SERVICE, "set_clipboard").await?;
        t.set_pasteboard_text(text).await.map_err(|e| format!("the pasteboard could not be written: {}", explain(&e)))
    }

    /// The location the phone reports, until `None` or the end of the helper (then its own again).
    pub async fn simulate_location(&mut self, at: Option<(f64, f64)>) -> Result<()> {
        let t = self.offering(ictl_device::controls::INSTRUMENTS_SERVICE, "set_location").await?;
        let r = match at {
            Some((latitude, longitude)) => t.simulate_location(latitude, longitude).await,
            None => t.clear_location().await,
        };
        r.map_err(|e| format!("the location could not be {}: {}", if at.is_some() { "simulated" } else { "cleared" }, explain(&e)))?;
        self.location = at;
        Ok(())
    }

    pub async fn screenshot(&mut self) -> Result<Vec<u8>> {
        match self.tunnel().await?.screenshot_png().await {
            Ok(png) => Ok(png),
            Err(_) => {
                self.close().await;
                self.tunnel().await?.screenshot_png().await.map_err(|e| explain(&e))
            }
        }
    }

    pub async fn frontmost(&mut self) -> Result<i64> {
        self.tunnel().await?.ax_frontmost_pid(AX_WAIT).await.map_err(|e| explain(&e))
    }

    pub async fn launch(&mut self, bundle: &str, arguments: &[String]) -> Result<u64> {
        let Some(path) = self.log.clone() else {
            let mut r = self.tunnel().await?.launch_fresh(bundle, arguments).await;
            if unlisted(&r) {
                self.close().await;
                r = self.tunnel().await?.launch_fresh(bundle, arguments).await;
            }
            return self.launched(bundle, r);
        };
        self.stop_logging();
        let r = self.tunnel().await?.launch_printing(bundle, arguments).await;
        let (pid, output) = r.map_err(|e| self.launched(bundle, Err(e)).unwrap_err())?;
        self.keep_log(path, pid, output).await?;
        Ok(pid)
    }

    pub async fn activate(&mut self, bundle: &str, url: Option<&str>) -> Result<u64> {
        let mut r = self.tunnel().await?.launch_foreground(bundle, url).await;
        if unlisted(&r) {
            self.close().await;
            r = self.tunnel().await?.launch_foreground(bundle, url).await;
        }
        self.launched(bundle, r)
    }

    fn launched(&self, bundle: &str, r: std::result::Result<u64, DeviceError>) -> Result<u64> {
        r.map_err(|e| format!("could not launch {bundle} (is it installed and the iPhone unlocked?): {}", explain(&e)))
    }

    async fn apps(&mut self) -> Result<&[AppInfo]> {
        if self.apps.is_empty() {
            let mut apps = self.device.list_apps(false).await.map_err(|e| explain(&e))?;
            apps.extend(self.device.list_apps(true).await.map_err(|e| explain(&e))?);
            self.apps = apps;
        }
        Ok(&self.apps)
    }

    /// The processes of `bundle`.
    pub async fn pids(&mut self, bundle: &str) -> Result<Vec<u64>> {
        let running = self.processes().await?;
        let known = !self.apps.is_empty();
        let mut found = self.pids_of(bundle, &running).await?;
        // An app installed or updated since the list was read is somewhere else.
        if found.is_empty() && known {
            self.apps.clear();
            found = self.pids_of(bundle, &running).await?;
        }
        Ok(found)
    }

    async fn pids_of(&mut self, bundle: &str, running: &[(u64, String)]) -> Result<Vec<u64>> {
        let apps = self.apps().await?;
        Ok(running
            .iter()
            .filter(|(_, exe)| ictl_device::apps::bundle_of_process(exe, apps).as_deref() == Some(bundle))
            .map(|(p, _)| *p)
            .collect())
    }

    pub async fn terminate(&mut self, bundle: &str) -> Result<()> {
        let pids = self.pids(bundle).await?;
        for pid in &pids {
            self.tunnel().await?.signal(*pid, 9).await.map_err(|e| explain(&e))?;
        }
        // A launch right after a kill fails while the old process is still listed.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !pids.is_empty() && Instant::now() < deadline {
            if !self.processes().await?.iter().any(|(p, _)| pids.contains(p)) {
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
        Ok(())
    }

    pub async fn app_for_url(&mut self, url: &str) -> Result<String> {
        let url = url.to_owned();
        ictl_device::apps::app_for_url(&url, self.apps().await?).ok_or_else(|| format!("no app on the iPhone opens {url}"))
    }
}

/// Installs an .ipa, or the folder of an .app.
pub async fn install(udid: &str, package: &std::path::Path) -> Result<()> {
    let device = Device::find(Some(udid)).await.map_err(|e| explain(&e))?;
    device.install(package).await.map_err(|e| format!("could not install: {}", explain(&e)))
}

/// The iPhones on USB.
pub async fn list() -> Result<Vec<serde_json::Value>> {
    let mut found = Vec::new();
    for usb in ictl_device::list_devices().await.map_err(|e| explain(&e))? {
        let device = Device::from_usb(&usb);
        let info = device.info().await.unwrap_or_default();
        let paired = device.paired().await.unwrap_or(true);
        // Unknown (a locked or unpaired iPhone does not say) is not "off".
        let developer_mode = if paired { device.developer_mode_enabled().await.ok() } else { None };
        found.push(serde_json::json!({"udid": device.udid, "name": info.name, "os": info.product_version,
            "model": info.product_type, "paired": paired, "developer_mode": developer_mode}));
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(id: u64, (x, y, w, h): (f64, f64, f64, f64), xc_type: i64) -> Target {
        let object = ictl_ax::ObjectRef { pid: 1, id, is_app: false };
        Target { object, frame: Frame { x, y, w, h }, xc_type, value: "Search".into(), placeholder: "Search".into(), focused: false }
    }

    #[test]
    fn without_touch_the_smallest_element_at_a_point_is_acted_on() {
        let all = [target(1, (0.0, 0.0, 393.0, 852.0), 1), target(2, (16.0, 700.0, 361.0, 54.0), 9), target(3, (300.0, 710.0, 20.0, 20.0), 9)];
        assert_eq!(target_at(&all, (100.0, 720.0)).map(|t| t.object.id), Some(2));
        assert_eq!(target_at(&all, (310.0, 720.0)).map(|t| t.object.id), Some(3));
        assert!(target_at(&all, (500.0, 10.0)).is_none());
        let field = target(4, (0.0, 0.0, 1.0, 1.0), 45);
        assert!(field.text_field() && field.text().is_empty() && !all[1].text_field());
    }

    #[test]
    fn a_service_the_tunnel_did_not_list_asks_for_a_new_tunnel() {
        assert!(unlisted::<u64>(&Err(DeviceError::Idevice("service not found".into()))));
        assert!(!unlisted::<u64>(&Err(DeviceError::NotConnected)));
        assert!(!unlisted(&Ok(1)));
    }
}
