//! The phone a flow runs on: an iPhone (ios.rs) or an Android phone or emulator (android.rs). Both give the
//! same screen model, in points (dp on Android), and take the same touches.

use std::sync::atomic::{AtomicBool, Ordering};

use ictl_device::Button;

use crate::android::Android;
use crate::ios::Iphone;
use crate::screen::Screen;
use crate::sim::Simulator;

pub type Result<T> = std::result::Result<T, String>;

static FAILED: AtomicBool = AtomicBool::new(false);

/// Whether the phone (not what a step looks for) failed since the last call.
pub fn take_failure() -> bool {
    FAILED.swap(false, Ordering::Relaxed)
}

pub fn note_failure() {
    FAILED.store(true, Ordering::Relaxed);
}

pub enum Phone {
    Ios(Box<Iphone>),
    Android(Box<Android>),
    Simulator(Box<Simulator>),
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Platform {
    Ios,
    Android,
    Simulator,
}

impl Platform {
    /// A step's "on".
    pub fn name(self) -> &'static str {
        if self == Platform::Android { "android" } else { "ios" }
    }
}

macro_rules! both {
    ($($(#[$doc:meta])* $name:ident($($arg:ident: $type:ty),*) -> $out:ty;)*) => {
        $($(#[$doc])* pub async fn $name(&mut self $(, $arg: $type)*) -> $out {
            match self {
                Phone::Ios(p) => p.$name($($arg),*).await,
                Phone::Android(p) => p.$name($($arg),*).await,
                Phone::Simulator(p) => p.$name($($arg),*).await,
            }
        })*
    };
}

impl Phone {
    pub async fn open(id: &str, platform: Platform) -> Result<Self> {
        Ok(match platform {
            Platform::Android => Phone::Android(Box::new(Android::open(id).await?)),
            Platform::Ios => Phone::Ios(Box::new(Iphone::open(id).await?)),
            Platform::Simulator => Phone::Simulator(Box::new(Simulator::open(id).await?)),
        })
    }

    pub fn android(&self) -> bool {
        matches!(self, Phone::Android(_))
    }

    pub fn simulator(&self) -> bool {
        matches!(self, Phone::Simulator(_))
    }

    pub fn platform(&self) -> &'static str {
        if self.android() { "android" } else { "ios" }
    }

    /// What a flow calls the Home Screen.
    pub fn home(&self) -> &'static str {
        if self.android() { "home" } else { "com.apple.springboard" }
    }

    both! {
        /// Must run before the process ends: an open HID session keeps an iPhone awake with its icon showing.
        close() -> ();
        refresh() -> ();
        /// Keeps the screen from turning off; called often.
        keep_awake() -> ();
        read() -> Result<Screen>;
        tap(p: (f64, f64)) -> Result<()>;
        double_tap(p: (f64, f64)) -> Result<()>;
        long_press(p: (f64, f64), seconds: f64) -> Result<()>;
        drag(from: (f64, f64), to: (f64, f64), hold: f64, seconds: f64) -> Result<()>;
        type_text(text: &str) -> Result<()>;
        /// A key by its USB keyboard usage, with the usages of the modifiers held.
        key(usage: u64, modifiers: &[u64]) -> Result<()>;
        press(button: Button) -> Result<()>;
        screenshot() -> Result<Vec<u8>>;
        /// What [`Self::launch`] gave for the app now in front.
        frontmost() -> Result<i64>;
        launch(bundle: &str, arguments: &[String]) -> Result<u64>;
        activate(bundle: &str, url: Option<&str>) -> Result<u64>;
        /// The numbers [`Self::frontmost`] gives while `bundle` is in front.
        pids(bundle: &str) -> Result<Vec<u64>>;
        terminate(bundle: &str) -> Result<()>;
        app_for_url(url: &str) -> Result<String>;
        /// From now on, what the app prints is kept for the file `to`.
        start_log(to: Option<std::path::PathBuf>) -> Result<()>;
        /// The file has all that `app` printed.
        end_log(app: &str) -> Result<()>;
    }

    /// The iPhone, for what only an iPhone over USB does; else why not.
    pub fn iphone(&mut self, kind: &str) -> Result<&mut Iphone> {
        match self {
            Phone::Ios(p) => Ok(p),
            Phone::Android(_) => Err(format!("'{kind}' is not available on Android")),
            Phone::Simulator(_) => Err(format!("'{kind}' is not available here on a Simulator: `anytap simulator` does it")),
        }
    }

    /// A button only Android has.
    pub async fn android_key(&mut self, code: u64) -> Result<()> {
        match self {
            Phone::Ios(_) | Phone::Simulator(_) => Err("only Android has that button".into()),
            Phone::Android(p) => p.press_key(code, 0).await,
        }
    }
}
