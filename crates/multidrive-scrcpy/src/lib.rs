//! One scrcpy server, media transport and ordered control stream per display.
mod adb;
mod control;
mod media;
mod session;
pub mod wireless;

pub use adb::{AdbClient, DisplayInfo, ScrcpyOptions};
pub use control::{ControlProtocol, ControlWriterActor, DeviceMessage};
pub use media::{ScrcpyStreamParser, StreamPacket};
pub use session::{ScrcpyLaneGuard, ScrcpySession};
