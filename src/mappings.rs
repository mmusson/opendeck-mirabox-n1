use image::{
    DynamicImage, Rgb, RgbImage,
    imageops::{FilterType, crop_imm, overlay},
};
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

// Screen strip geometry, dialled in on hardware with the probes in examples/.
//
// The strip is ONE continuous 420x80 display with no physical gaps. The firmware exposes it as
// three slots at fixed origins (0, 150, 300, measured with `examples/strip_origins.rs`), but
// those tiles are a dead end for layout: a key column does not line up with a tile, it straddles
// the boundary, so no amount of padding inside tile N can put its artwork over key N.
//
// What makes it tractable is that a write to the FIRST slot is not clipped to its tile — a
// full-width image sent there covers the whole strip and takes precedence over the other two
// (seen on hardware, where a 420px ruler in slot 0 painted over the markers in slots 1 and 2).
//
// So the strip is treated as one canvas: all three encoder images are composited at their own x
// positions and written as a single image to slot 0. Columns are free-standing coordinates
// rather than multiples of a tile width, and the black between them is the gap.
pub const STRIP_WIDTH: usize = 420;
pub const STRIP_HEIGHT: usize = 80;

/// Where each encoder's artwork starts on the strip. Independent values, because the hardware's
/// tile boundaries have nothing to do with where the key columns fall. Measured against the keys
/// themselves with `examples/strip_cols.rs`, which draws the same outline on the strip and on the
/// key below it: the spacing is 149, not the 150 of the tile origins.
pub const STRIP_COLUMN_X: [usize; ENCODER_COUNT] = [0, 149, 298];

/// Width of each encoder's artwork, measured the same way: the strip is shorter than the keys'
/// pitch would suggest, so a column is narrower than a key's lit area.
pub const STRIP_COLUMN_WIDTH: usize = 84;

// Every column has to land on the canvas.
const _: () = assert!(STRIP_COLUMN_X[ENCODER_COUNT - 1] + STRIP_COLUMN_WIDTH <= STRIP_WIDTH);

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

    /// Format for the whole screen strip, written as one image to the FIRST strip slot (device
    /// index `KEY_COUNT`). The strip shares the keys' image protocol.
    pub fn strip_image_format(&self) -> ImageFormat {
        ImageFormat {
            mode: ImageMode::JPEG,
            size: (STRIP_WIDTH, STRIP_HEIGHT),
            rotation: ImageRotation::Rot0,
            mirror: ImageMirroring::None,
        }
    }

    /// Paints the three encoder images onto one strip-wide canvas, each in its own column. Empty
    /// slots stay black, which is also the gap between columns, so the whole strip can be written
    /// in a single operation.
    ///
    /// OpenDeck renders every encoder image at 200x100 — 2:1 — while a column here is 84x80, very
    /// nearly square, and it puts two quite different things in that canvas:
    ///
    ///   * an action icon, drawn as a square tile centred with wide blank margins either side;
    ///   * a dial readout (title, icon, value, progress bar) that uses the full 2:1 width.
    ///
    /// Neither a plain fit nor a plain centre-crop handles both: fitting shrinks an icon's blank
    /// margins along with the icon, and cropping to the column's aspect slices the ends off a
    /// dial readout.
    ///
    /// So the background margin is measured and discarded first, and only what is left is fitted
    /// into the column. An icon loses its padding and fills the strip's height; a dial readout has
    /// no padding to lose, so it is scaled down whole and centred, with nothing cut off.
    pub fn compose_strip(&self, slots: &[Option<DynamicImage>; ENCODER_COUNT]) -> DynamicImage {
        let (column, height) = (STRIP_COLUMN_WIDTH as u32, STRIP_HEIGHT as u32);
        let mut canvas = RgbImage::from_pixel(STRIP_WIDTH as u32, height, Rgb([0, 0, 0]));

        for (slot, x) in slots.iter().zip(STRIP_COLUMN_X) {
            let Some(image) = slot else { continue };

            let source = image.to_rgb8();
            let (cx, cy, cw, ch) = content_bounds(&source);
            let content = crop_imm(&source, cx, cy, cw, ch).to_image();

            let art = DynamicImage::ImageRgb8(content)
                .resize(column, height, FilterType::Lanczos3)
                .to_rgb8();
            let x = x as i64 + (column.saturating_sub(art.width()) / 2) as i64;
            let y = (height.saturating_sub(art.height()) / 2) as i64;
            overlay(&mut canvas, &art, x, y);
        }

        DynamicImage::ImageRgb8(canvas)
    }
}

/// How far a channel may stray from the background colour and still count as background. JPEG
/// ringing puts a few units of noise into what was a flat fill, so an exact match is too strict.
const BACKGROUND_TOLERANCE: i32 = 12;

/// The bounding box of everything that is not background, as `(x, y, width, height)`.
///
/// The background colour is taken from the top-left pixel, which is margin in every layout
/// OpenDeck produces. An image that is entirely background returns its own full bounds, so a
/// blank slot is still drawn blank rather than collapsing to nothing.
fn content_bounds(image: &RgbImage) -> (u32, u32, u32, u32) {
    let background = *image.get_pixel(0, 0);
    let is_background = |pixel: &Rgb<u8>| {
        pixel
            .0
            .iter()
            .zip(background.0)
            .all(|(a, b)| (*a as i32 - b as i32).abs() <= BACKGROUND_TOLERANCE)
    };

    let (mut left, mut top) = (u32::MAX, u32::MAX);
    let (mut right, mut bottom) = (0u32, 0u32);

    for (x, y, pixel) in image.enumerate_pixels() {
        if is_background(pixel) {
            continue;
        }
        left = left.min(x);
        top = top.min(y);
        right = right.max(x);
        bottom = bottom.max(y);
    }

    if left == u32::MAX {
        return (0, 0, image.width(), image.height());
    }

    (left, top, right - left + 1, bottom - top + 1)
}

#[derive(Debug, Clone)]
pub struct CandidateDevice {
    pub id: String,
    pub dev: HidDeviceInfo,
    pub kind: Kind,
}

