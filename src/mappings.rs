use image::{DynamicImage, Rgb, RgbImage, imageops::FilterType, imageops::overlay};
use mirajazz::{
    device::DeviceQuery,
    types::{HidDeviceInfo, ImageFormat, ImageMirroring, ImageMode, ImageRotation},
};

// Must be unique between all the plugins, 2 characters long and match `DeviceNamespace` field in `manifest.json`
pub const DEVICE_NAMESPACE: &str = "n1";

// Mirabox N1: 15 LCD keys arranged like a numpad — 5 rows x 3 columns.
// Encoders (3), ordered left-to-right as `src/inputs.rs` maps them:
// 0 = extra button A, 1 = extra button B, 2 = knob (rotate + press).
pub const ROW_COUNT: usize = 5;
pub const COL_COUNT: usize = 3;
pub const KEY_COUNT: usize = ROW_COUNT * COL_COUNT;
pub const ENCODER_COUNT: usize = 3;

// Screen strip geometry, dialled in on hardware with `examples/strip_align.rs`, which draws the
// same test pattern on the keys and the strip and lets each value be adjusted from the knob until
// the two line up.
//
// The strip is ONE continuous 420x80 display with no physical gaps. Each encoder's image is
// drawn 1:1 at a fixed origin — 0, 150, 300, measured with `examples/strip_origins.rs` — so the
// three tiles are 150 apart and any gap between them has to be part of the image itself.
//
// 150 is also the key column pitch (19mm at 7.92 px/mm), which is what makes this work: because
// the tiles repeat on the same pitch as the keys, one inset aligns all three.
//
// The strip's left edge lines up with the LIT edge of the first key image, not with the keycap,
// so the artwork starts at x=0 with no inset: tile N's origin already sits over key column N's
// image. The artwork is one key's lit area, 14mm = 111px, and the remaining 39px at the right of
// each tile is black — that padding is what reads as the gap between the three images.
//
// The last tile is truncated: the panel ends at 420, so only 120 of its 150 px are visible. The
// artwork ends at 415, inside that, but anything relying on the full width would be cut.
pub const STRIP_WIDTH: usize = 420;
pub const STRIP_HEIGHT: usize = 80;
pub const SEGMENT_WIDTH: usize = 150;

/// Visible width of the artwork inside each strip tile: one key's lit area, so a strip image
/// matches the key image below it.
pub const SEGMENT_CONTENT_WIDTH: usize = 111;

/// Left inset of the artwork within its tile. Zero: the strip's left edge is already level with
/// the first key image's left edge, so the artwork is flush and all the padding falls right.
pub const SEGMENT_CONTENT_X: usize = 0;

// The artwork must fit inside its tile, and inside the truncated last one.
const _: () = assert!(SEGMENT_CONTENT_X + SEGMENT_CONTENT_WIDTH <= SEGMENT_WIDTH);
const _: () = assert!(2 * SEGMENT_WIDTH + SEGMENT_CONTENT_X + SEGMENT_CONTENT_WIDTH <= STRIP_WIDTH);

#[derive(Debug, Clone)]
pub enum Kind {
    N1,
}

// All N1 variants expose their vendor HID interface on usage page 65440 / usage id 1
// (confirmed from the device's HID report descriptor).
const USAGE_PAGE: u16 = 65440;
const USAGE_ID: u16 = 1;

/// A supported device: its USB vendor/product id and the `Kind` that drives it. To support
/// another unit, add a row here and a matching udev rule — `QUERIES` and `Kind::from_vid_pid`
/// are both derived from this table.
pub struct DeviceSpec {
    pub vid: u16,
    pub pid: u16,
    pub kind: Kind,
}

pub const SPECS: &[DeviceSpec] = &[
    DeviceSpec { vid: 0x6603, pid: 0x1000, kind: Kind::N1 },
    DeviceSpec { vid: 0x0300, pid: 0x3007, kind: Kind::N1 },
    DeviceSpec { vid: 0x5548, pid: 0x1002, kind: Kind::N1 },
];

/// HID queries for every supported device, derived from `SPECS`.
pub const QUERIES: [DeviceQuery; SPECS.len()] = {
    const SEED: DeviceQuery = DeviceQuery::new(USAGE_PAGE, USAGE_ID, 0, 0);

    let mut queries = [SEED; SPECS.len()];
    let mut i = 0;
    while i < SPECS.len() {
        queries[i] = DeviceQuery::new(USAGE_PAGE, USAGE_ID, SPECS[i].vid, SPECS[i].pid);
        i += 1;
    }
    queries
};

impl Kind {
    /// Matches devices VID+PID pairs to correct kinds
    pub fn from_vid_pid(vid: u16, pid: u16) -> Option<Self> {
        SPECS
            .iter()
            .find(|spec| spec.vid == vid && spec.pid == pid)
            .map(|spec| spec.kind.clone())
    }

    /// There is no point relying on manufacturer/device names reported by the USB stack,
    /// so we return custom names for all the kinds of devices
    pub fn human_name(&self) -> String {
        match &self {
            Self::N1 => "Mirabox N1",
        }
        .to_string()
    }

    /// Returns protocol version for device
    pub fn protocol_version(&self) -> usize {
        match self {
            // N1 has a unique serial and a 1024-byte output endpoint, matching the v3 generation.
            // If connecting fails, try version 2.
            Self::N1 => 3,
        }
    }

    /// Some devices boot into a different layer (the N1 starts as a numpad) and must be switched
    /// into their "PC / stream-dock" mode before they display host images. `set_mode(3)` does this
    /// for the N1. Must be sent AFTER the device is initialized.
    pub fn mode(&self) -> Option<u8> {
        match self {
            Self::N1 => Some(3),
        }
    }

    pub fn image_format(&self) -> ImageFormat {
        // Dialled in with `examples/strip_align.rs`: at the previous 108x104 the panel clipped the
        // image on the right and, badly, at the bottom. 96x88 is the largest that lands whole.
        ImageFormat {
            mode: ImageMode::JPEG,
            size: (96, 88),
            rotation: ImageRotation::Rot0,
            mirror: ImageMirroring::None,
        }
    }

    /// Image format for the screen-strip segments (one slot per encoder). The strip shares the
    /// keys' image protocol; segments live at device indices KEY_COUNT + encoder_position.
    ///
    /// This is the whole tile, not the visible artwork — see `letterbox_encoder_image`.
    pub fn encoder_image_format(&self) -> ImageFormat {
        ImageFormat {
            mode: ImageMode::JPEG,
            size: (SEGMENT_WIDTH, STRIP_HEIGHT),
            rotation: ImageRotation::Rot0,
            mirror: ImageMirroring::None,
        }
    }

    /// Fits an encoder image into one strip tile: the artwork is scaled to
    /// `SEGMENT_CONTENT_WIDTH` x `STRIP_HEIGHT` and placed `SEGMENT_CONTENT_X` in from the left
    /// of a black `SEGMENT_WIDTH`-wide canvas.
    ///
    /// The tiles are drawn edge to edge on a continuous panel, so without this every image would
    /// touch its neighbours; the black remainder of each tile is what separates them, and lines
    /// the artwork up with the keys underneath.
    pub fn letterbox_encoder_image(&self, image: DynamicImage) -> DynamicImage {
        let (width, height) = (SEGMENT_WIDTH as u32, STRIP_HEIGHT as u32);
        let content_width = SEGMENT_CONTENT_WIDTH as u32;

        let content = image
            .resize_exact(content_width, height, FilterType::Lanczos3)
            .to_rgb8();

        let mut canvas = RgbImage::from_pixel(width, height, Rgb([0, 0, 0]));
        overlay(&mut canvas, &content, SEGMENT_CONTENT_X as i64, 0);

        DynamicImage::ImageRgb8(canvas)
    }
}

#[derive(Debug, Clone)]
pub struct CandidateDevice {
    pub id: String,
    pub dev: HidDeviceInfo,
    pub kind: Kind,
}
