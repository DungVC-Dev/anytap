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
        };
        if !phone.tunnel().await?.ax_supported() {
            let info = phone.device.info().await.map_err(|e| explain(&e))?;
            if info.major_version() >= 27 {
                phone.mount().await?;
                if phone.tunnel().await?.ax_supported() {
                    return Ok(phone);
                }
            }
            phone.close().await;
            return Err(format!(
                "iOS {} is too old: anytap needs iOS 27 or later",
                info.product_version
            ));
        }
        Ok(phone)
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
        if let Some(t) = self.tunnel.take() {
            t.close().await;
        }
    }

    async fn tunnel(&mut self) -> Result<&mut Tunnel> {
        if self.tunnel.is_none() {
            // A replugged iPhone has a new usbmuxd number, which the old handle does not reach.
            self.device = Device::find(Some(&self.device.udid)).await.map_err(|e| explain(&e))?;
            self.tunnel = Some(self.device.open_tunnel().await.map_err(|e| explain(&e))?);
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

    pub async fn tap(&mut self, (x, y): (f64, f64)) -> Result<()> {
        let r = self.hid().await?.tap(x, y).await;
        self.touched(r).await
    }

    pub async fn double_tap(&mut self, (x, y): (f64, f64)) -> Result<()> {
        let h = self.hid().await?;
        let mut r = h.tap(x, y).await;
        if r.is_ok() {
            sleep(Duration::from_millis(80)).await;
            r = h.tap(x, y).await;
        }
        self.touched(r).await
    }

    pub async fn long_press(&mut self, (x, y): (f64, f64), seconds: f64) -> Result<()> {
        let r = self.hid().await?.long_press(x, y, seconds).await;
        self.touched(r).await
    }

    pub async fn drag(&mut self, from: (f64, f64), to: (f64, f64), hold: f64, seconds: f64) -> Result<()> {
        let h = self.hid().await?;
        let r = if hold > 0.0 { h.held_drag(from, to, hold, seconds).await } else { h.drag(from, to, seconds).await };
        self.touched(r).await
    }

    pub async fn type_text(&mut self, text: &str) -> Result<()> {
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
        let r = self.hid().await?.key(usage, modifiers).await;
        self.touched(r).await
    }

    pub async fn press(&mut self, button: Button) -> Result<()> {
        let r = self.hid().await?.press(button).await;
        self.touched(r).await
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
            let r = self.tunnel().await?.launch_fresh(bundle, arguments).await;
            return self.launched(bundle, r);
        };
        self.stop_logging();
        let r = self.tunnel().await?.launch_printing(bundle, arguments).await;
        let (pid, output) = r.map_err(|e| self.launched(bundle, Err(e)).unwrap_err())?;
        self.keep_log(path, pid, output).await?;
        Ok(pid)
    }

    pub async fn activate(&mut self, bundle: &str, url: Option<&str>) -> Result<u64> {
        let r = self.tunnel().await?.launch_foreground(bundle, url).await;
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
