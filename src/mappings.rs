use image::{
    DynamicImage, Rgb, RgbImage,
    imageops::{FilterType, crop_imm, overlay},
};
use mirajazz::{
    device::DeviceQuery,
    types::{HidDeviceInfo, ImageFormat, ImageMirroring, ImageMode, ImageRotation},
};

/// Must be unique between all the plugins, 2 characters long and match `DeviceNamespace` field in
/// `manifest.json`
pub const DEVICE_NAMESPACE: &str = "n1";

// Mirabox N1: 15 LCD keys arranged like a numpad — 5 rows x 3 columns.
// Encoders (3), ordered left-to-right as `src/inputs.rs` maps them:
// 0 = extra button A, 1 = extra button B, 2 = knob (rotate + press).
pub const ROW_COUNT: usize = 5;
pub const COL_COUNT: usize = 3;
pub const KEY_COUNT: usize = ROW_COUNT * COL_COUNT;
pub const ENCODER_COUNT: usize = 3;

// The strip is one continuous 384x80 physical display. The firmware exposes it as three slots at
// fixed origins 0, 150, 300, which is also the pitch of the controls above it.
//
// A write to the first slot is not clipped to its tile, so a full-width image sent there covers
// the whole strip and takes precedence over the other two slots. Treat it as one canvas: all
// three encoder images are composited at their own x positions and written as a single image to
// slot 0.
//
// The width was measured with `examples/strip_width.rs`, which holds a feature's pixel size fixed
// while changing the declared width of the image around it. The feature's physical size did not
// change, so the panel does not scale what it is sent: anything past 384 is simply dropped.
pub const STRIP_WIDTH: usize = 384;
pub const STRIP_HEIGHT: usize = 80;

/// Where each encoder's column starts. One column per control, at the controls' own pitch.
pub const STRIP_COLUMN_X: [usize; ENCODER_COUNT] = [0, 150, 300];

/// Width of a column: an icon plus the margin either side, `6 + STRIP_ICON_SIZE + 6`.
pub const STRIP_COLUMN_WIDTH: usize = 84;

/// Where a dial readout starts, and how wide it may be. A readout is not a square tile and has
/// nothing to gain from sitting inside a column, so it takes the margins as well — and the last
/// one, which has no neighbour to its right, reaches back into the gap on its left and runs to
/// the end of the panel. These spans tile the strip exactly: 84 + 66 + 84 + 33 + 117 = 384.
pub const STRIP_READOUT_X: [usize; ENCODER_COUNT] = [0, 150, 267];
pub const STRIP_READOUT_WIDTH: [usize; ENCODER_COUNT] = [84, 84, 117];

// Every column and readout has to land on the canvas.
const _: () = assert!(STRIP_COLUMN_X[ENCODER_COUNT - 1] + STRIP_COLUMN_WIDTH <= STRIP_WIDTH);
const _: () =
    assert!(STRIP_READOUT_X[ENCODER_COUNT - 1] + STRIP_READOUT_WIDTH[ENCODER_COUNT - 1] <= STRIP_WIDTH);

/// Side of an icon on the strip. OpenDeck draws an action's icon into a 72x72 tile inside its
/// 200x100 encoder canvas, so an icon is given a square of its own here too, centred in the
/// column rather than stretched to its full width. Matching that 72 exactly keeps the icon
/// pixel-for-pixel: OpenDeck scales it down with a nearest-neighbour filter, so scaling it back
/// up here only coarsens what is already there.
pub const STRIP_ICON_SIZE: u32 = 72;

/// How wide a source's content may be, relative to its height, and still be treated as an icon.
/// An icon's tile is square or near enough; a dial readout is wider than 2:1, and is fitted to
/// the column instead so none of it is lost.
const STRIP_ICON_MAX_ASPECT: u32 = 2;

const _: () = assert!(STRIP_ICON_SIZE as usize <= STRIP_COLUMN_WIDTH);
const _: () = assert!(STRIP_ICON_SIZE as usize <= STRIP_HEIGHT);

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
        // Dialled in on hardware with `examples/key_size.rs`. The lit area is about 106x104 and
        // the image is anchored at its top-left, so anything smaller leaves dead space along the
        // right and bottom — obvious on an icon with a dark surround, invisible on full-bleed
        // artwork. OpenDeck's key artwork is square (144x144), so the format is kept square too:
        // a shorter image squashes every key vertically. 104 is the largest square that fits.
        ImageFormat {
            mode: ImageMode::JPEG,
            size: (104, 104),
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
    /// So the background margin is measured and discarded first, and what happens next depends on
    /// the shape of what is left:
    ///
    ///   * an icon gets a SQUARE crop around its content, scaled to `STRIP_ICON_SIZE`. Its tile
    ///     is square on OpenDeck's side, so keeping it square here stops a logo with empty bands
    ///     above and below from being treated as a wide image and left short;
    ///   * anything wider than `STRIP_ICON_MAX_ASPECT` — a dial readout — keeps its aspect ratio
    ///     and is fitted to its readout span, letterboxed above and below. Cropping it square
    ///     would throw away most of the readout, and stretching it distorted the speaker glyph
    ///     and the bar; the wider span for the last slot buys back most of the size that fitting
    ///     costs.
    ///
    /// The two cases also get different room. An icon is centred in its column, under its
    /// control; a readout takes the wider span, which for the last slot reaches into the gap on
    /// its left and out to the end of the panel.
    pub fn compose_strip(&self, slots: &[Option<DynamicImage>; ENCODER_COUNT]) -> DynamicImage {
        let height = STRIP_HEIGHT as u32;
        let mut canvas = RgbImage::from_pixel(STRIP_WIDTH as u32, height, Rgb([0, 0, 0]));

        for (i, slot) in slots.iter().enumerate() {
            let Some(image) = slot else { continue };

            let source = image.to_rgb8();
            let (sw, sh) = (source.width(), source.height());
            let (cx, cy, cw, ch) = content_bounds(&source);

            let (art, span_x, span_w) = if cw <= ch * STRIP_ICON_MAX_ASPECT {
                // Square the crop up around the content, then scale it to the icon size.
                let side = cw.max(ch).min(sw.min(sh));
                let x = (cx + cw / 2).saturating_sub(side / 2).min(sw - side);
                let y = (cy + ch / 2).saturating_sub(side / 2).min(sh - side);

                let art = DynamicImage::ImageRgb8(crop_imm(&source, x, y, side, side).to_image())
                    .resize_exact(STRIP_ICON_SIZE, STRIP_ICON_SIZE, FilterType::Lanczos3)
                    .to_rgb8();

                (art, STRIP_COLUMN_X[i] as u32, STRIP_COLUMN_WIDTH as u32)
            } else {
                let span = STRIP_READOUT_WIDTH[i] as u32;
                let art = DynamicImage::ImageRgb8(crop_imm(&source, cx, cy, cw, ch).to_image())
                    .resize(span, height, FilterType::Lanczos3)
                    .to_rgb8();

                (art, STRIP_READOUT_X[i] as u32, span)
            };

            let x = (span_x + span_w.saturating_sub(art.width()) / 2) as i64;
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



#[cfg(test)]
mod tests {
    use super::*;

    const BG: Rgb<u8> = Rgb([0, 0, 0]);
    const INK: Rgb<u8> = Rgb([200, 60, 255]);

    /// An encoder canvas with a block of content at the given position and size.
    fn canvas(x0: u32, y0: u32, w: u32, h: u32) -> DynamicImage {
        DynamicImage::ImageRgb8(RgbImage::from_fn(200, 100, |x, y| {
            if x >= x0 && y >= y0 && x < x0 + w && y < y0 + h { INK } else { BG }
        }))
    }

    /// The bounding box of inked pixels in a composed strip. Lanczos scaling rings a few units
    /// either side of a hard edge, so anything near black is treated as background.
    fn ink_bounds(strip: &DynamicImage) -> (u32, u32, u32, u32) {
        let rgb = strip.to_rgb8();
        let (mut l, mut t, mut r, mut b) = (u32::MAX, u32::MAX, 0, 0);
        for (x, y, p) in rgb.enumerate_pixels() {
            if p.0.iter().all(|c| *c < 64) {
                continue;
            }
            l = l.min(x);
            t = t.min(y);
            r = r.max(x);
            b = b.max(y);
        }
        (l, t, r - l + 1, b - t + 1)
    }

    fn compose_one(slot: usize, image: DynamicImage) -> DynamicImage {
        let mut slots: [Option<DynamicImage>; ENCODER_COUNT] = Default::default();
        slots[slot] = Some(image);
        Kind::N1.compose_strip(&slots)
    }

    #[test]
    fn a_square_icon_becomes_a_square_tile_centred_in_its_column() {
        // OpenDeck's icon tile: 72x72 centred in the 200x100 canvas.
        let strip = compose_one(0, canvas(64, 14, 72, 72));
        let (x, y, w, h) = ink_bounds(&strip);

        let inset = (STRIP_COLUMN_WIDTH as u32 - STRIP_ICON_SIZE) / 2;
        assert_eq!((w, h), (STRIP_ICON_SIZE, STRIP_ICON_SIZE));
        assert_eq!(x, inset, "centred in the column");
        assert_eq!(y, (STRIP_HEIGHT as u32 - STRIP_ICON_SIZE) / 2, "centred vertically");
    }

    #[test]
    fn an_icon_with_empty_bands_is_still_squared_up() {
        // A logo that only inks 72x47 of its square tile must not be treated as a wide image.
        let strip = compose_one(1, canvas(64, 25, 72, 47));
        let (x, _, w, h) = ink_bounds(&strip);

        // The ink keeps its own proportions inside the square tile, so it is 47/72 of the icon
        // size tall, give or take the filter's edge spread.
        let expected = 47 * STRIP_ICON_SIZE / 72;
        assert_eq!(w, STRIP_ICON_SIZE);
        assert!(h.abs_diff(expected) <= 2, "expected about {expected} tall, got {h}");
        assert_eq!(x, STRIP_COLUMN_X[1] as u32 + (STRIP_COLUMN_WIDTH as u32 - STRIP_ICON_SIZE) / 2);
    }

    #[test]
    fn a_wide_readout_fills_its_span_keeping_its_aspect() {
        // The volume dial: 168x72, wider than 2:1. It takes the full width of the last slot's
        // span — which reaches the panel's end — and is letterboxed rather than distorted.
        let strip = compose_one(2, canvas(16, 16, 168, 72));
        let (x, y, w, h) = ink_bounds(&strip);

        let span = STRIP_READOUT_WIDTH[2] as u32;
        let expected = 72 * span / 168;

        assert_eq!(w, span);
        assert_eq!(x, STRIP_READOUT_X[2] as u32);
        assert_eq!(x + w, STRIP_WIDTH as u32, "reaches the end of the panel");
        assert!(h.abs_diff(expected) <= 2, "expected about {expected} tall, got {h}");
        assert!(
            y.abs_diff((STRIP_HEIGHT as u32 - h) / 2) <= 1,
            "letterboxed evenly, got y {y} for height {h}"
        );
    }

    #[test]
    fn an_icon_in_the_last_slot_stays_under_its_control() {
        // The wider readout span must not drag a plain icon off to the left.
        let strip = compose_one(2, canvas(64, 14, 72, 72));
        let (x, _, w, _) = ink_bounds(&strip);

        let inset = (STRIP_COLUMN_WIDTH as u32 - STRIP_ICON_SIZE) / 2;
        assert_eq!(w, STRIP_ICON_SIZE);
        assert_eq!(x, STRIP_COLUMN_X[2] as u32 + inset);
    }
}

