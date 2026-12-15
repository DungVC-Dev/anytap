//! anytap: what Xcode's Device Hub and `devicectl` set on an iPhone, through the same services, with no Xcode:
//! the orientation (CoreDevice `devicecontrol`), light or dark (CoreDevice `configuration`), the pasteboard
//! (CoreDevice `pasteboardservice`) and a simulated location (the developer disk image's Instruments service,
//! `LocationSimulation`). The services and their messages are idevice's (jkcoxson/idevice, MIT).

use std::time::Duration;

use idevice::{
    ReadWrite, RsdService,
    core_device::{ConfigurationServiceClient, Orientation, OrientationServiceClient, RotationDirection, UserInterfaceStyle},
    dvt::{location_simulation::LocationSimulationClient, remote_server::RemoteServerClient},
};

use crate::{DeviceError, Result, Tunnel, limit, pasteboard};

pub const ORIENTATION_SERVICE: &str = "com.apple.coredevice.devicecontrol";
pub const CONFIGURATION_SERVICE: &str = "com.apple.coredevice.configuration";
pub const PASTEBOARD_SERVICE: &str = "com.apple.coredevice.pasteboardservice";
pub const INSTRUMENTS_SERVICE: &str = "com.apple.instruments.dtservicehub";

/// The way the phone is held, as `devicectl device orientation` names it.
fn orientation_name(o: &Orientation) -> String {
    match o {
        Orientation::Portrait => "portrait".into(),
        Orientation::PortraitUpsideDown => "portraitUpsideDown".into(),
        Orientation::LandscapeLeft => "landscapeLeft".into(),
        Orientation::LandscapeRight => "landscapeRight".into(),
        Orientation::FaceUp => "faceUp".into(),
        Orientation::FaceDown => "faceDown".into(),
        Orientation::Unknown(s) => s.clone(),
    }
}

/// What a rotation left the phone at.
#[derive(Debug, Clone)]
pub struct Turned {
    /// portrait, portraitUpsideDown, landscapeLeft or landscapeRight
    pub orientation: String,
    /// Orientation Lock is on: the screen does not follow.
    pub locked: bool,
}

/// The DVT connection a simulated location lives on: the iPhone goes back to its own location when it closes.
pub(crate) type LocationHold = RemoteServerClient<Box<dyn ReadWrite>>;

impl Tunnel {
    /// Turns the phone a quarter, the way it would be held: `left` is counter-clockwise.
    pub async fn rotate(&mut self, left: bool) -> Result<Turned> {
        limit("rotate the device", Duration::from_secs(15), async {
            let mut c = OrientationServiceClient::connect_rsd(&mut self.adapter, &mut self.handshake).await?;
            let way = if left { RotationDirection::Left } else { RotationDirection::Right };
            let s = c.rotate(way).await?;
            let orientation = match s.orientation {
                Orientation::FaceUp | Orientation::FaceDown => s.non_flat_orientation,
                o => o,
            };
            Ok(Turned { orientation: orientation_name(&orientation), locked: s.locked })
        })
        .await
    }

    /// Light or dark, for the whole phone, as Settings › Display & Brightness sets it.
    pub async fn set_dark(&mut self, dark: bool) -> Result<()> {
        limit("set the appearance", Duration::from_secs(15), async {
            let mut c = ConfigurationServiceClient::connect_rsd(&mut self.adapter, &mut self.handshake).await?;
            let style = if dark { UserInterfaceStyle::Dark } else { UserInterfaceStyle::Light };
            c.set_user_interface_style(style).await?;
            Ok(())
        })
        .await
    }

    /// The pasteboard's first text, if it has one.
    pub async fn pasteboard_text(&mut self) -> Result<Option<String>> {
        limit("read the pasteboard", Duration::from_secs(10), async {
            Ok(pasteboard::read(&mut self.adapter, &mut self.handshake).await?.text)
        })
        .await
    }

    /// Puts `text` on the pasteboard, as if copied in another app. An app that pastes it may ask first (iOS calls
    /// the writer "dtpasteboardd").
    pub async fn set_pasteboard_text(&mut self, text: &str) -> Result<()> {
        limit("write the pasteboard", Duration::from_secs(10), async {
            pasteboard::write(&mut self.adapter, &mut self.handshake, &pasteboard::text_items(text)).await
        })
        .await
    }

    /// Simulates the phone being at `at` (latitude, longitude) until [`Self::clear_location`] or the tunnel closes;
    /// the DVT connection is kept for that.
    pub async fn simulate_location(&mut self, latitude: f64, longitude: f64) -> Result<()> {
        if !(latitude.is_finite() && longitude.is_finite() && latitude.abs() <= 90.0 && longitude.abs() <= 180.0) {
            return Err(DeviceError::InvalidInput("latitude is -90 to 90 and longitude -180 to 180".into()));
        }
        let r = limit("simulate a location", Duration::from_secs(20), async {
            if self.location.is_none() {
                self.location = Some(RemoteServerClient::connect_rsd(&mut self.adapter, &mut self.handshake).await?);
            }
            let hold = self.location.as_mut().expect("just made");
            LocationSimulationClient::new(hold).await?.set(latitude, longitude).await?;
            Ok(())
        })
        .await;
        if r.is_err() {
            self.location = None;
        }
        r
    }

    /// The phone's own location again. Nothing to do when none is simulated through this tunnel.
    pub async fn clear_location(&mut self) -> Result<()> {
        let Some(mut hold) = self.location.take() else { return Ok(()) };
        limit("clear the simulated location", Duration::from_secs(10), async {
            LocationSimulationClient::new(&mut hold).await?.clear().await?;
            Ok(())
        })
        .await
    }

    /// Whether a location is simulated through this tunnel.
    pub fn location_simulated(&self) -> bool {
        self.location.is_some()
    }
}
