//! The menu bar icon, drawn as vector paths: the cup of `icons/cup-outline.svg` and
//! `icons/cup-filled.svg` on an 18 pt canvas, the bar under it of `icons/cup-*-bar.svg` while
//! your own session runs, and the warning dot.
//!
//! Without a dot the icon is a template image of bitmaps rendered once, at 1×, 2× and 3×, so
//! AppKit picks the sharpest for the screen and tints it for light, dark, tinted and Increase
//! Contrast menu bars; nothing is drawn again when it shows. With a dot it is not a template,
//! since the dot keeps its amber or red: its drawing handler paints the cup in the label colour of
//! the menu bar it is drawn in, cuts a gap around the dot, and fills the dot.

use std::collections::HashMap;

use block2::RcBlock;
use objc2::AllocAnyThread;
use objc2::rc::Retained;
use objc2::runtime::Bool;
use objc2_app_kit::{
    NSBezierPath, NSBitmapImageRep, NSColor, NSCompositingOperation, NSGraphicsContext, NSImage,
    NSLineCapStyle, NSLineJoinStyle,
};
use objc2_foundation::{NSPoint, NSRect, NSSize};

use super::ffi;
use crate::core::{Badge, Icon};

/// 18 pt square.
pub const SIZE: f64 = 18.0;
/// [`SIZE`] in whole points.
const POINTS: usize = 18;
/// The scales the template bitmaps are rendered at.
pub const SCALES: [u32; 3] = [1, 2, 3];

/// The SVGs' canvas is 256 units wide; their drawing sits in `translate(11.2,-9.34) scale(0.92)`.
const UNIT: f64 = SIZE / 256.0;
const GROUP_SCALE: f64 = 0.92;
const GROUP_X: f64 = 11.2;
const GROUP_Y: f64 = -9.34;

/// The images made so far, one per icon state.
#[derive(Debug, Default)]
pub struct Icons {
    made: HashMap<Icon, Retained<NSImage>>,
}

impl Icons {
    #[must_use]
    pub fn new() -> Icons {
        Icons::default()
    }

    /// The image for `icon`, made on first use.
    pub fn image(&mut self, icon: Icon) -> Retained<NSImage> {
        self.made.entry(icon).or_insert_with(|| image(icon)).clone()
    }
}

/// A new image for `icon`: a template of bitmaps without a dot, a drawing handler with one.
#[must_use]
pub fn image(icon: Icon) -> Retained<NSImage> {
    let size = NSSize::new(SIZE, SIZE);
    match icon.badge {
        None => {
            let image = NSImage::initWithSize(NSImage::alloc(), size);
            for scale in SCALES {
                if let Some(rep) = render(scale, |_| cup(icon, &NSColor::blackColor())) {
                    image.addRepresentation(&rep);
                }
            }
            // Template: AppKit tints it for the menu bar it is in.
            image.setTemplate(true);
            image
        }
        Some(badge) => {
            let draw = RcBlock::new(move |_: NSRect| {
                cup(icon, &NSColor::labelColor());
                dot(badge);
                Bool::YES
            });
            // AppKit copies the block and may call it on any thread whenever it draws the image,
            // at the scale and in the appearance it draws in. It captures only `Copy` values,
            // and drawing paths in the current context is safe on any thread (Apple,
            // Thread Safety Summary).
            NSImage::imageWithSize_flipped_drawingHandler(size, false, &draw)
        }
    }
}

/// An 18 pt bitmap at `scale` pixels per point, transparent, with `draw` run in it (given the
/// scale); `None` when AppKit refuses the bitmap.
#[must_use]
pub fn render(scale: u32, draw: impl FnOnce(u32)) -> Option<Retained<NSBitmapImageRep>> {
    let px = POINTS * usize::try_from(scale).ok()?;
    let rep = ffi::bitmap(px, px)?;
    // Points: the context draws in the rep's size and scales to its pixels.
    rep.setSize(NSSize::new(SIZE, SIZE));
    let context = NSGraphicsContext::graphicsContextWithBitmapImageRep(&rep)?;
    NSGraphicsContext::saveGraphicsState_class();
    NSGraphicsContext::setCurrentContext(Some(&context));
    draw(scale);
    context.flushGraphics();
    NSGraphicsContext::restoreGraphicsState_class();
    Some(rep)
}

/// A point of the SVGs' cup group, in points with y up.
fn at(x: f64, y: f64) -> NSPoint {
    NSPoint::new(
        (GROUP_X + GROUP_SCALE * x) * UNIT,
        SIZE - (GROUP_Y + GROUP_SCALE * y) * UNIT,
    )
}

/// A length of the cup group, in points.
fn len(units: f64) -> f64 {
    units * GROUP_SCALE * UNIT
}

/// The SVG's quadratic `Q c, to` from the current point.
fn quad(path: &NSBezierPath, control: (f64, f64), to: (f64, f64)) {
    path.curveToPoint_controlPoint(at(to.0, to.1), at(control.0, control.1));
}

/// Draws the cup in `colour`: its body outlined, or filled with two wisps of steam above it while
/// awake, with the bar under it while your session runs.
pub fn cup(icon: Icon, colour: &NSColor) {
    colour.set();
    // `M 44,142 Q 44,124 62,124 H 146 Q 164,124 164,142 V 196 Q 164,226 134,226 H 74
    // Q 44,226 44,196 Z`
    let body = NSBezierPath::bezierPath();
    body.moveToPoint(at(44.0, 142.0));
    quad(&body, (44.0, 124.0), (62.0, 124.0));
    body.lineToPoint(at(146.0, 124.0));
    quad(&body, (164.0, 124.0), (164.0, 142.0));
    body.lineToPoint(at(164.0, 196.0));
    quad(&body, (164.0, 226.0), (134.0, 226.0));
    body.lineToPoint(at(74.0, 226.0));
    quad(&body, (44.0, 226.0), (44.0, 196.0));
    body.closePath();
    // `M 164,142 A 31,31 0 1 1 164,196`: the large arc to the right of its chord, whose centre
    // is √(31² − 27²) units right of the chord's middle.
    let handle = NSBezierPath::bezierPath();
    handle.moveToPoint(at(164.0, 142.0));
    let offset = (31.0_f64.powi(2) - 27.0_f64.powi(2)).sqrt();
    let angle = 27.0_f64.atan2(-offset).to_degrees();
    handle.appendBezierPathWithArcWithCenter_radius_startAngle_endAngle_clockwise(
        at(164.0 + offset, 169.0),
        len(31.0),
        angle,
        -angle,
        true,
    );
    // `M 44,262 H 164`: the bar, below the cup.
    let bar = NSBezierPath::bezierPath();
    if icon.session {
        bar.moveToPoint(at(44.0, 262.0));
        bar.lineToPoint(at(164.0, 262.0));
    }
    for path in [&body, &handle, &bar] {
        path.setLineWidth(len(20.0));
        path.setLineJoinStyle(NSLineJoinStyle::Round);
        path.setLineCapStyle(NSLineCapStyle::Round);
        path.stroke();
    }
    if !icon.awake {
        return;
    }
    body.fill();
    // `M 88,92 C 98,83 98,71 88,62 C 78,53 78,41 88,36`, and the same 32 units right.
    for dx in [0.0, 32.0] {
        let steam = NSBezierPath::bezierPath();
        steam.moveToPoint(at(88.0 + dx, 92.0));
        steam.curveToPoint_controlPoint1_controlPoint2(
            at(88.0 + dx, 62.0),
            at(98.0 + dx, 83.0),
            at(98.0 + dx, 71.0),
        );
        steam.curveToPoint_controlPoint1_controlPoint2(
            at(88.0 + dx, 36.0),
            at(78.0 + dx, 53.0),
            at(78.0 + dx, 41.0),
        );
        steam.setLineWidth(len(18.0));
        steam.setLineCapStyle(NSLineCapStyle::Round);
        steam.stroke();
    }
}

/// The dot: 5 pt across at the top right (centred at 220,36 of the SVGs' 256-unit canvas),
/// with a 1 pt gap cut out of the cup around it so it reads on its own.
fn dot(badge: Badge) {
    let (cx, cy, r) = (220.0 * (SIZE / 256.0), SIZE - 36.0 * (SIZE / 256.0), 2.5);
    let circle = |r: f64| {
        NSBezierPath::bezierPathWithOvalInRect(NSRect::new(
            NSPoint::new(cx - r, cy - r),
            NSSize::new(2.0 * r, 2.0 * r),
        ))
    };
    if let Some(context) = NSGraphicsContext::currentContext() {
        context.saveGraphicsState();
        context.setCompositingOperation(NSCompositingOperation::Clear);
        circle(r + 1.0).fill();
        context.restoreGraphicsState();
    }
    let colour = match badge {
        Badge::Attention => NSColor::systemOrangeColor(),
        Badge::Alert => NSColor::systemRedColor(),
    };
    colour.setFill();
    circle(r).fill();
}
