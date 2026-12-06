//! Just enough text: find a system face, shape it, measure it, draw it.
//!
//! Two callers need this and neither should own it — the window draws tab
//! labels into its framebuffer, and the reflowable pipelines draw body text
//! into a page bitmap. Both are the same operation on a `&mut [u32]`, so both
//! use this.
//!
//! This module used to be Latin-only, on purpose: `fontdue` maps one character
//! to one glyph, which is not shaping, so Devanagari clusters did not form,
//! Arabic did not join and Thai marks landed beside their base instead of over
//! it. Three crates fix that and nothing above this file changes:
//!
//! * **harfrust** — the Rust port of HarfBuzz. It turns a string into glyphs
//!   with positions, applying the font's own GSUB/GPOS rules.
//! * **skrifa** — parses the font and scales glyph outlines, which we fill here.
//!   (It reads the same `read-fonts` model harfrust does, so the two agree on
//!   every table they touch.)
//! * **unicode-bidi** — decides the visual order of mixed-direction lines. A
//!   line that mixes Latin and Arabic is laid out as runs, not as one string.
//!
//! The public API is deliberately unchanged from the fontdue version:
//! `measure`, `elide`, `wrap`, `draw`, `draw_bold`. A caller never learns that
//! text got harder.

use std::cell::RefCell;
use std::collections::HashMap;

use harfrust::{Buffer, Direction, Font as ShapingFont, ShapeOptions, ShaperFont};
use skrifa::bitmap::{BitmapData, Origin};
use skrifa::instance::{LocationRef, Size};
use skrifa::outline::{DrawSettings, HintingInstance, HintingOptions, OutlinePen};
use skrifa::{FontRef, GlyphId, MetadataProvider};
use unicode_bidi::BidiInfo;

/// Supersampling factor per axis when filling a glyph outline.
///
/// 4×4 puts seventeen coverage levels across a pixel edge, which is enough that
/// a stem at 13px looks like a stem rather than a staircase. It costs sixteen
/// samples per pixel and the result is cached per glyph per size, so each one
/// is paid once.
const SUPERSAMPLE: u32 = 4;

/// Find a sans face the system already has and hold on to it.
pub struct TextRenderer {
    face: Option<Face>,
    /// Faces tried in order when the primary lacks a glyph. Empty when there
    /// is no primary or no system fonts were found.
    fallbacks: Vec<Face>,
}

struct Face {
    /// The font file, kept because `FontRef` borrows rather than owns.
    bytes: Vec<u8>,
    index: u32,
    /// The owned model harfrust shapes against. One copy of the data sits here
    /// and one in `bytes`; both are references into the same file, not two
    /// parses, and a font is a few hundred kilobytes.
    font: ShapingFont,
    /// Font units per em, the bridge between font units and pixels.
    upem: f32,
    /// Rasterised glyphs, keyed by glyph id and pixel size. A page of prose has
    /// a few hundred distinct glyph/size pairs and several thousand glyphs, so
    /// this is the difference between rasterising a letter once and 300 times.
    glyphs: RefCell<HashMap<(u32, u32), GlyphImage>>,
}

/// One rasterised glyph, positioned relative to the pen and the baseline.
#[derive(Clone, Default)]
struct GlyphImage {
    /// Left edge of the bitmap, in pixels from the pen.
    x: i32,
    /// Top edge of the bitmap, in pixels above the baseline.
    y: i32,
    width: u32,
    height: u32,
    /// 8-bit coverage, `width * height` bytes, row-major. Empty for colour
    /// (bitmap) glyphs, which carry their pixels in `rgba` instead.
    coverage: Vec<u8>,
    /// Colour pixels for bitmap (emoji) glyphs, `width * height` entries in
    /// `0xAARRGGBB` order, row-major. Empty for outline and mask glyphs.
    rgba: Vec<u32>,
    /// Whether `rgba` is stored pre-multiplied (CBDT BGRA strikes are;
    /// decoded PNGs are not). Ignored when `rgba` is empty.
    premul: bool,
}

impl TextRenderer {
    /// Load a face.
    ///
    /// `FEATHER_FONT` names a font file to use instead of whatever the system
    /// offers. Two reasons it exists: a reader may want a different face, and a
    /// rendering test needs one fixed face or its baseline means nothing — the
    /// same page scored 0% against a baseline made here and 14% on a CI runner
    /// whose fonts differed.
    pub fn load() -> Self {
        if let Some(path) = std::env::var_os("FEATHER_FONT") {
            let path = std::path::PathBuf::from(path);
            match std::fs::read(&path)
                .map_err(|e| e.to_string())
                .and_then(|data| Face::new(data, 0).map_err(|e| e.to_string()))
            {
                Ok(face) => {
                    return TextRenderer {
                        face: Some(face),
                        fallbacks: system_faces(),
                    }
                }
                Err(e) => eprintln!(
                    "feather: FEATHER_FONT is set to {} but could not be read ({e}) — \
                     falling back to a system face",
                    path.display()
                ),
            }
        }

        let face = (|| {
            let mut db = fontdb::Database::new();
            db.load_system_fonts();
            let query = fontdb::Query {
                families: &[fontdb::Family::SansSerif],
                ..fontdb::Query::default()
            };
            // Ask for the generic sans family first; if the system has no
            // mapping for it, fall back to any face at all. A viewer with the
            // wrong typeface is fine; a viewer with no glyphs is broken, and
            // some minimal environments (CI images, containers) have fonts but
            // no generic-family metadata to resolve against.
            let id = db
                .query(&query)
                .or_else(|| db.faces().next().map(|face| face.id))?;
            let (data, index) = db.with_face_data(id, |data, index| (data.to_vec(), index))?;
            Face::new(data, index).ok()
        })();

        if face.is_none() {
            eprintln!("feather: no system font found — text will be blank");
        }
        TextRenderer {
            face,
            fallbacks: system_faces(),
        }
    }

    pub fn is_available(&self) -> bool {
        self.face.is_some() || !self.fallbacks.is_empty()
    }

    fn all_faces(&self) -> Vec<&Face> {
        let mut v = Vec::new();
        if let Some(f) = &self.face {
            v.push(f);
        }
        for f in &self.fallbacks {
            v.push(f);
        }
        v
    }

    fn face_index_for(&self, ch: char, faces: &[&Face]) -> usize {
        for (i, f) in faces.iter().enumerate() {
            if f.has_char(ch) {
                return i;
            }
        }
        0
    }

    fn segment_faces<'a>(&self, text: &'a str, faces: &[&Face]) -> Vec<(&'a str, usize)> {
        let mut out = Vec::new();
        if faces.is_empty() {
            return out;
        }
        let mut seg_start = 0usize;
        let mut prev_face: Option<usize> = None;
        let mut byte = 0usize;
        for ch in text.chars() {
            let f = self.face_index_for(ch, faces);
            if prev_face.is_none() {
                prev_face = Some(f);
                seg_start = byte;
            } else if prev_face != Some(f) {
                out.push((&text[seg_start..byte], prev_face.unwrap()));
                seg_start = byte;
                prev_face = Some(f);
            }
            byte += ch.len_utf8();
        }
        if let Some(pf) = prev_face {
            if seg_start < text.len() {
                out.push((&text[seg_start..], pf));
            }
        }
        out
    }

    pub fn measure(&self, text: &str, px: f32) -> f32 {
        let faces = self.all_faces();
        if faces.is_empty() {
            // A rough fallback so layout still works without a font.
            return text.chars().count() as f32 * px * 0.55;
        }
        let mut total = 0.0;
        for run in visual_runs(text) {
            for (seg, idx) in self.segment_faces(run.text, &faces) {
                total += faces[idx].measure(seg, px);
            }
        }
        total
    }

    /// Shorten with an ellipsis until it fits.
    pub fn elide(&self, text: &str, px: f32, max_width: f32) -> String {
        if self.measure(text, px) <= max_width {
            return text.to_string();
        }
        let mut out = String::new();
        for ch in text.chars() {
            let mut candidate = out.clone();
            candidate.push(ch);
            candidate.push('…');
            if self.measure(&candidate, px) > max_width {
                break;
            }
            out.push(ch);
        }
        out.push('…');
        out
    }

    /// Greedy word wrap. Returns the lines, without a trailing empty one.
    pub fn wrap(&self, text: &str, px: f32, max_width: f32) -> Vec<String> {
        let mut lines = Vec::new();
        let mut current = String::new();

        for word in text.split_whitespace() {
            if current.is_empty() {
                // A single word wider than the column still gets its own line
                // rather than being dropped.
                current.push_str(word);
                continue;
            }
            let mut candidate = current.clone();
            candidate.push(' ');
            candidate.push_str(word);
            if self.measure(&candidate, px) <= max_width {
                current = candidate;
            } else {
                lines.push(std::mem::take(&mut current));
                current.push_str(word);
            }
        }
        if !current.is_empty() {
            lines.push(current);
        }
        lines
    }

    /// Draw a line with its baseline at `baseline`.
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &self,
        buf: &mut [u32],
        dst_w: u32,
        dst_h: u32,
        x: f32,
        baseline: f32,
        text: &str,
        px: f32,
        colour: u32,
        clip: (i32, i32, i32, i32),
    ) {
        let faces = self.all_faces();
        if faces.is_empty() {
            return;
        }
        let runs = visual_runs(text);
        let mut pen = x;
        for run in &runs {
            for (seg, idx) in self.segment_faces(run.text, &faces) {
                let f = faces[idx];
                let (glyphs, advance) = f.shape_run(
                    &Run {
                        text: seg,
                        rtl: run.rtl,
                    },
                    px,
                );
                for g in &glyphs {
                    let image = f.glyph(g.glyph, px);
                    if image.width == 0 || image.height == 0 {
                        continue;
                    }
                    let gx = pen + g.x + image.x as f32;
                    let gy = baseline - g.y - image.y as f32;
                    let ix = gx.round() as i32;
                    let iy = gy.round() as i32;
                    if !image.rgba.is_empty() {
                        blit_color(
                            buf,
                            dst_w,
                            dst_h,
                            ix,
                            iy,
                            image.width as usize,
                            image.height as usize,
                            &image.rgba,
                            image.premul,
                            clip,
                        );
                    } else {
                        blit_alpha(
                            buf,
                            dst_w,
                            dst_h,
                            ix,
                            iy,
                            image.width as usize,
                            image.height as usize,
                            &image.coverage,
                            colour,
                            clip,
                        );
                    }
                }
                pen += advance;
            }
        }
    }

    /// Faux-bold: draw the same glyphs twice, a fraction of a pixel apart.
    ///
    /// There is one face loaded, not a family, so real bold is not available.
    /// Two passes at this size is indistinguishable from it and costs one extra
    /// blit per glyph.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_bold(
        &self,
        buf: &mut [u32],
        dst_w: u32,
        dst_h: u32,
        x: f32,
        baseline: f32,
        text: &str,
        px: f32,
        colour: u32,
        clip: (i32, i32, i32, i32),
    ) {
        let faces = self.all_faces();
        if faces.is_empty() {
            return;
        }
        let runs = visual_runs(text);
        let mut pen = x;
        for run in &runs {
            for (seg, idx) in self.segment_faces(run.text, &faces) {
                let f = faces[idx];
                let (glyphs, advance) = f.shape_run(
                    &Run {
                        text: seg,
                        rtl: run.rtl,
                    },
                    px,
                );
                for g in &glyphs {
                    let image = f.glyph(g.glyph, px);
                    if image.width == 0 || image.height == 0 {
                        continue;
                    }
                    let gx = pen + g.x + image.x as f32;
                    let gy = baseline - g.y - image.y as f32;
                    let is_color = !image.rgba.is_empty();
                    for dx in [0.0f32, 0.6f32] {
                        let ix = (gx + dx).round() as i32;
                        let iy = gy.round() as i32;
                        if is_color {
                            blit_color(
                                buf,
                                dst_w,
                                dst_h,
                                ix,
                                iy,
                                image.width as usize,
                                image.height as usize,
                                &image.rgba,
                                image.premul,
                                clip,
                            );
                        } else {
                            blit_alpha(
                                buf,
                                dst_w,
                                dst_h,
                                ix,
                                iy,
                                image.width as usize,
                                image.height as usize,
                                &image.coverage,
                                colour,
                                clip,
                            );
                        }
                    }
                }
                pen += advance;
            }
        }
    }
}

impl Face {
    fn new(bytes: Vec<u8>, index: u32) -> Result<Face, String> {
        let font = ShapingFont::new(bytes.clone(), index)
            .ok_or_else(|| "not a font this build can read".to_string())?;
        let upem = font.units_per_em() as f32;
        if upem <= 0.0 {
            return Err("the font declares no em square".to_string());
        }
        Ok(Face {
            bytes,
            index,
            font,
            upem,
            glyphs: RefCell::new(HashMap::new()),
        })
    }

    /// Whether this face carries a glyph for the character.
    fn has_char(&self, ch: char) -> bool {
        let Ok(font) = FontRef::from_index(&self.bytes, self.index) else {
            return false;
        };
        font.charmap().map(ch).is_some()
    }

    /// Total advance of a line, in pixels.
    fn measure(&self, text: &str, px: f32) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        let mut total = 0.0;
        for run in visual_runs(text) {
            total += self.shape_run(&run, px).1;
        }
        total
    }

    /// Shape one directional run, returning its glyphs and total advance.
    ///
    /// Positions come back in font units — harfrust shapes at units-per-em and
    /// leaves the scaling to the caller — so everything is multiplied by
    /// `px / upem` on the way out.
    fn shape_run(&self, run: &Run<'_>, px: f32) -> (Vec<Positioned>, f32) {
        let mut buf = Buffer::new();
        buf.push_str(run.text);
        buf.set_direction(if run.rtl {
            Direction::RightToLeft
        } else {
            Direction::LeftToRight
        });
        // Fills in the script and language the run did not state; the direction
        // above is kept, because the bidi pass already decided it.
        buf.guess_segment_properties();

        let shaper = ShaperFont::new(&self.font);
        if harfrust::shape(&shaper, &mut buf, ShapeOptions::default()).is_err() {
            return (Vec::new(), 0.0);
        }

        let k = px / self.upem;
        let mut pen = 0.0;
        let mut out = Vec::with_capacity(buf.len());
        for (info, pos) in buf.glyph_infos().iter().zip(buf.glyph_positions()) {
            out.push(Positioned {
                glyph: GlyphId::new(info.glyph_id),
                x: pen + pos.x_offset as f32 * k,
                y: pos.y_offset as f32 * k,
            });
            pen += pos.x_advance as f32 * k;
        }
        (out, pen)
    }

    /// Rasterise a glyph at a pixel size, from the cache when it is there.
    fn glyph(&self, glyph: GlyphId, px: f32) -> GlyphImage {
        let key = (glyph.to_u32(), px.to_bits());
        if let Some(hit) = self.glyphs.borrow().get(&key) {
            return hit.clone();
        }
        let image = self.rasterise(glyph, px);
        self.glyphs.borrow_mut().insert(key, image.clone());
        image
    }

    fn rasterise(&self, glyph: GlyphId, px: f32) -> GlyphImage {
        let Ok(font) = FontRef::from_index(&self.bytes, self.index) else {
            return GlyphImage::default();
        };
        let outlines = font.outline_glyphs();
        if let Some(outline) = outlines.get(glyph) {
            // Hint when the font carries instructions for this size: stems land
            // on pixel boundaries instead of straddling them, which is the whole
            // point of hinting. Fall back to the unhinted outline if the face
            // has no instructions or the hinter refuses (a malformed table).
            let mut path = Path::default();
            let hinted = HintingInstance::new(
                &outlines,
                Size::new(px),
                LocationRef::default(),
                HintingOptions::default(),
            )
            .ok();
            let draw_result = match &hinted {
                Some(instance) => outline.draw(DrawSettings::hinted(instance, false), &mut path),
                None => outline.draw(
                    DrawSettings::unhinted(Size::new(px), LocationRef::default()),
                    &mut path,
                ),
            };
            if draw_result.is_ok() {
                let image = path.fill();
                if image.width != 0 && image.height != 0 {
                    return image;
                }
            }
        }

        // No outline (or an empty one): this is usually an emoji or another
        // bitmap glyph. Fall back to the font's embedded bitmap strikes and
        // blit their decoded pixels instead of drawing nothing.
        self.rasterise_bitmap(&font, glyph, px)
    }

    fn rasterise_bitmap(&self, font: &FontRef<'_>, glyph: GlyphId, px: f32) -> GlyphImage {
        let strikes = font.bitmap_strikes();
        let Some(bg) = strikes.glyph_for_size(Size::new(px), glyph) else {
            return GlyphImage::default();
        };

        let upem = self.upem;
        let ppem_x = bg.ppem_x;
        let ppem_y = bg.ppem_y;
        if ppem_x <= 0.0 || ppem_y <= 0.0 {
            return GlyphImage::default();
        }
        let sx = px / ppem_x;
        let sy = px / ppem_y;

        // Decode the strike's native pixels first, tracking their real size
        // (a PNG may disagree with the strike's declared dimensions).
        let native_w: u32;
        let native_h: u32;
        let mut color_pixels: Vec<u32> = Vec::new();
        let mut mask_pixels: Vec<u8> = Vec::new();
        let mut premul = false;
        let is_color;

        match &bg.data {
            BitmapData::Bgra(data) => {
                native_w = bg.width;
                native_h = bg.height;
                if native_w == 0 || native_h == 0 {
                    return GlyphImage::default();
                }
                let n = (native_w * native_h) as usize;
                if data.len() < n * 4 {
                    return GlyphImage::default();
                }
                color_pixels = vec![0u32; n];
                for i in 0..n {
                    let b = data[i * 4] as u32;
                    let g = data[i * 4 + 1] as u32;
                    let r = data[i * 4 + 2] as u32;
                    let a = data[i * 4 + 3] as u32;
                    color_pixels[i] = (a << 24) | (r << 16) | (g << 8) | b;
                }
                premul = true;
                is_color = true;
            }
            BitmapData::Png(data) => {
                let Ok(img) = image::load_from_memory(data) else {
                    return GlyphImage::default();
                };
                let rgba = img.to_rgba8();
                native_w = rgba.width();
                native_h = rgba.height();
                if native_w == 0 || native_h == 0 {
                    return GlyphImage::default();
                }
                let n = (native_w * native_h) as usize;
                color_pixels = vec![0u32; n];
                for (i, p) in rgba.pixels().enumerate() {
                    color_pixels[i] = ((p[3] as u32) << 24)
                        | ((p[0] as u32) << 16)
                        | ((p[1] as u32) << 8)
                        | (p[2] as u32);
                }
                premul = false;
                is_color = true;
            }
            BitmapData::Mask(mask) => {
                native_w = bg.width;
                native_h = bg.height;
                if native_w == 0 || native_h == 0 {
                    return GlyphImage::default();
                }
                let Ok(cov) = mask.decode(native_w, native_h) else {
                    return GlyphImage::default();
                };
                mask_pixels = cov;
                is_color = false;
            }
        }

        let target_w = ((native_w as f32) * sx).round().max(1.0) as u32;
        let target_h = ((native_h as f32) * sy).round().max(1.0) as u32;

        // Scale the decoded pixels to the requested size.
        let (final_rgba, final_mask) = if is_color {
            (
                scale_color(&color_pixels, native_w, native_h, target_w, target_h),
                Vec::new(),
            )
        } else {
            (
                Vec::new(),
                scale_mask(&mask_pixels, native_w, native_h, target_w, target_h),
            )
        };

        // Position the bitmap relative to the pen and baseline. `image.x` is
        // the left edge and `image.y` the top edge, in pixels above the
        // baseline, matching the outline path's convention.
        let origin_shift_y = match bg.placement_origin {
            Origin::TopLeft => 0.0f32,
            Origin::BottomLeft => -(native_h as f32),
        };
        let outer_x = bg.bearing_x * (px / upem);
        let outer_y = -bg.bearing_y * (px / upem);
        let final_y_glifo = outer_y + sy * (-bg.inner_bearing_y + origin_shift_y);
        let image_x = (outer_x + sx * bg.inner_bearing_x).round() as i32;
        let image_y = (-final_y_glifo).round() as i32;

        GlyphImage {
            x: image_x,
            y: image_y,
            width: target_w,
            height: target_h,
            coverage: final_mask,
            rgba: final_rgba,
            premul,
        }
    }
}

/// One shaped glyph, relative to the start of its run.
struct Positioned {
    glyph: GlyphId,
    /// Horizontal offset from the pen, in pixels.
    x: f32,
    /// Vertical offset from the baseline, in pixels, positive upwards.
    y: f32,
}

/// A stretch of text with one direction.
struct Run<'a> {
    text: &'a str,
    rtl: bool,
}

/// Split a line into visual runs.
///
/// The common case — a line with no right-to-left characters — is one run and
/// costs one `chars().any()`. Only a mixed line pays for the bidi algorithm,
/// and its runs come back in the order they should be drawn, which is the whole
/// point: Arabic is drawn right-to-left even inside a Latin paragraph.
fn visual_runs(text: &str) -> Vec<Run<'_>> {
    let has_rtl = text.chars().any(is_rtl);
    if !has_rtl {
        return vec![Run { text, rtl: false }];
    }

    let bidi = BidiInfo::new(text, None);
    let Some(para) = bidi.paragraphs.first() else {
        return vec![Run { text, rtl: false }];
    };

    let mut runs = Vec::new();
    // `visual_runs` hands back the resolved level of every byte, plus the byte
    // ranges of the runs in the order they should be drawn. A run's direction
    // is the level at its first byte.
    let (levels, ranges) = bidi.visual_runs(para, para.range.clone());
    for range in ranges {
        let piece = &text[range.clone()];
        if piece.is_empty() {
            continue;
        }
        let rtl = levels.get(range.start).map(|l| l.is_rtl()).unwrap_or(false);
        runs.push(Run { text: piece, rtl });
    }
    if runs.is_empty() {
        vec![Run { text, rtl: false }]
    } else {
        runs
    }
}

/// Characters strong enough to need the bidi algorithm, in the ranges a
/// document viewer actually meets: Hebrew, Arabic, Syriac, Thaana, NKo,
/// Samaritan, the Arabic presentation forms and the RTL embedding controls.
///
/// This is a cheap pre-filter, not the Unicode property. A false positive costs
/// one bidi pass; a false negative would draw a line backwards.
fn is_rtl(c: char) -> bool {
    matches!(c as u32,
        0x0590..=0x05FF     // Hebrew
        | 0x0600..=0x06FF   // Arabic
        | 0x0700..=0x074F   // Syriac
        | 0x0750..=0x077F   // Arabic Supplement
        | 0x0780..=0x07BF   // Thaana
        | 0x07C0..=0x07FF   // NKo
        | 0x0800..=0x083F   // Samaritan
        | 0x0840..=0x085F   // Mandaic
        | 0x08A0..=0x08FF   // Arabic Extended-A
        | 0xFB1D..=0xFDFF   // Hebrew + Arabic presentation forms A
        | 0xFE70..=0xFEFF   // Arabic presentation forms B
        | 0x10800..=0x10FFF // Phoenician, Kharoshthi, Aramaic, …
        | 0x1E800..=0x1EFFF // Adlam, Arabic mathematical forms
        | 0x202B..=0x202E   // RLE, RLO, PDF
        | 0x2066..=0x2069   // LRI, RLI, FSI, PDI
    )
}

// ------------------------------------------------------------------ outline

/// Collects a glyph outline as flattened polylines, in pixels and y-up.
#[derive(Default)]
struct Path {
    contours: Vec<Vec<(f32, f32)>>,
    current: Vec<(f32, f32)>,
    start: (f32, f32),
    last: (f32, f32),
}

impl Path {
    fn begin(&mut self) {
        if self.current.len() > 1 {
            self.contours.push(std::mem::take(&mut self.current));
        } else {
            self.current.clear();
        }
    }

    /// Flatten a quadratic. Eight steps is plenty at the sizes a viewer draws;
    /// the error is far below one supersample.
    fn quad(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        let (x0, y0) = self.last;
        const STEPS: usize = 8;
        for i in 1..=STEPS {
            let t = i as f32 / STEPS as f32;
            let mt = 1.0 - t;
            let px = mt * mt * x0 + 2.0 * mt * t * cx + t * t * x;
            let py = mt * mt * y0 + 2.0 * mt * t * cy + t * t * y;
            self.current.push((px, py));
            self.last = (px, py);
        }
    }

    fn cubic(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        let (x0, y0) = self.last;
        const STEPS: usize = 12;
        for i in 1..=STEPS {
            let t = i as f32 / STEPS as f32;
            let mt = 1.0 - t;
            let px = mt * mt * mt * x0
                + 3.0 * mt * mt * t * cx0
                + 3.0 * mt * t * t * cx1
                + t * t * t * x;
            let py = mt * mt * mt * y0
                + 3.0 * mt * mt * t * cy0
                + 3.0 * mt * t * t * cy1
                + t * t * t * y;
            self.current.push((px, py));
            self.last = (px, py);
        }
    }

    /// Fill the contours with the nonzero winding rule and supersample them
    /// down to an 8-bit coverage bitmap.
    ///
    /// The alternative was to link a real rasteriser, and `vello_cpu` is
    /// already in the tree through hayro for PDF pages — but a glyph is a
    /// filled polygon with maybe two hundred edges, and sixteen samples per
    /// pixel of a scanline fill is both exact enough and small enough to keep
    /// here, next to the thing that needs it.
    fn fill(&mut self) -> GlyphImage {
        self.begin();
        if self.contours.is_empty() {
            return GlyphImage::default();
        }

        let mut min_x = f32::MAX;
        let mut min_y = f32::MAX;
        let mut max_x = f32::MIN;
        let mut max_y = f32::MIN;
        for contour in &self.contours {
            for &(x, y) in contour {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
        if !(max_x > min_x && max_y > min_y) {
            // A space, or a glyph with no ink.
            return GlyphImage::default();
        }

        // One pixel of padding on the left and top absorbs the rounding when
        // the bitmap is blitted at a rounded pen position.
        let left = min_x.floor() - 1.0;
        let top = max_y.ceil() + 1.0;
        let width = (max_x.ceil() - left).max(1.0) as u32;
        let height = (top - min_y.floor()).max(1.0) as u32;

        let ss = SUPERSAMPLE;
        let cols = width * ss;
        let rows = height * ss;
        let mut covered = vec![0u8; (cols * rows) as usize];

        // Outline space is y-up; bitmap space is y-down, so flipping here keeps
        // every later loop reading top to bottom like the image it builds.
        let to_x = |x: f32| (x - left) * ss as f32;
        let to_y = |y: f32| (top - y) * ss as f32;

        let mut crossings: Vec<(f32, i32)> = Vec::new();
        for row in 0..rows {
            // Sample centres, in the same supersampled space the edges were
            // mapped into above — mixing the two scales here is what turns a
            // letter into a smear.
            let y = row as f32 + 0.5;

            crossings.clear();
            for contour in &self.contours {
                for i in 0..contour.len() {
                    let a = contour[i];
                    let b = contour[(i + 1) % contour.len()];
                    let (ay, by) = (to_y(a.1), to_y(b.1));
                    if (ay <= y) == (by <= y) {
                        continue;
                    }
                    let t = (y - ay) / (by - ay);
                    let x = to_x(a.0) + t * (to_x(b.0) - to_x(a.0));
                    // An edge heading down the bitmap adds winding, one heading
                    // up removes it. Which sign is "inside" does not matter, only
                    // that the two cancel.
                    crossings.push((x, if by > ay { 1 } else { -1 }));
                }
            }
            if crossings.len() < 2 {
                continue;
            }
            crossings.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));

            let base = row * cols;
            let mut winding = 0;
            for i in 0..crossings.len() {
                winding += crossings[i].1;
                if winding == 0 || i + 1 >= crossings.len() {
                    continue;
                }
                // Sample centres sit at col + 0.5, so a span [x0, x1) covers
                // the columns whose centre it contains.
                let start = ((crossings[i].0 - 0.5).ceil() as i64).max(0);
                let end = ((crossings[i + 1].0 - 0.5).ceil() as i64).min(cols as i64);
                for col in start..end {
                    covered[base as usize + col as usize] = 1;
                }
            }
        }

        let per_pixel = ss * ss;
        let mut coverage = vec![0u8; (width * height) as usize];
        for py in 0..height {
            for px_index in 0..width {
                let mut sum = 0u32;
                for sy in 0..ss {
                    let row = py * ss + sy;
                    let base = row * cols + px_index * ss;
                    for sx in 0..ss {
                        sum += covered[(base + sx) as usize] as u32;
                    }
                }
                coverage[(py * width + px_index) as usize] = (sum * 255 / per_pixel) as u8;
            }
        }

        GlyphImage {
            x: left as i32,
            y: top.round() as i32,
            width,
            height,
            coverage,
            rgba: Vec::new(),
            premul: false,
        }
    }
}

impl OutlinePen for Path {
    fn move_to(&mut self, x: f32, y: f32) {
        self.begin();
        self.current.push((x, y));
        self.start = (x, y);
        self.last = (x, y);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        if self.current.is_empty() {
            self.current.push(self.start);
        }
        self.current.push((x, y));
        self.last = (x, y);
    }

    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        if self.current.is_empty() {
            self.current.push(self.start);
            self.last = self.start;
        }
        self.quad(cx0, cy0, x, y);
    }

    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        if self.current.is_empty() {
            self.current.push(self.start);
            self.last = self.start;
        }
        self.cubic(cx0, cy0, cx1, cy1, x, y);
    }

    fn close(&mut self) {
        self.begin();
        self.last = self.start;
    }
}

/// Nearest-neighbour scale of an 8-bit mask bitmap.
fn scale_mask(src: &[u8], sw: u32, sh: u32, tw: u32, th: u32) -> Vec<u8> {
    if sw == 0 || sh == 0 || tw == 0 || th == 0 {
        return Vec::new();
    }
    let mut dst = vec![0u8; (tw * th) as usize];
    for y in 0..th {
        let sy = ((y * sh) / th).min(sh - 1);
        for x in 0..tw {
            let sx = ((x * sw) / tw).min(sw - 1);
            dst[(y * tw + x) as usize] = src[(sy * sw + sx) as usize];
        }
    }
    dst
}

/// Nearest-neighbour scale of a colour bitmap.
fn scale_color(src: &[u32], sw: u32, sh: u32, tw: u32, th: u32) -> Vec<u32> {
    if sw == 0 || sh == 0 || tw == 0 || th == 0 {
        return Vec::new();
    }
    let mut dst = vec![0u32; (tw * th) as usize];
    for y in 0..th {
        let sy = ((y * sh) / th).min(sh - 1);
        for x in 0..tw {
            let sx = ((x * sw) / tw).min(sw - 1);
            dst[(y * tw + x) as usize] = src[(sy * sw + sx) as usize];
        }
    }
    dst
}

/// Composite an 8-bit coverage bitmap in one colour, clipped to a rectangle.
#[allow(clippy::too_many_arguments)]
fn blit_alpha(
    buf: &mut [u32],
    dst_w: u32,
    dst_h: u32,
    x0: i32,
    y0: i32,
    w: usize,
    h: usize,
    coverage: &[u8],
    colour: u32,
    clip: (i32, i32, i32, i32),
) {
    let (cx0, cy0, cx1, cy1) = clip;
    let r = (colour >> 16) & 0xff;
    let g = (colour >> 8) & 0xff;
    let b = colour & 0xff;

    for row in 0..h {
        let y = y0 + row as i32;
        if y < 0 || y >= dst_h as i32 || y < cy0 || y >= cy1 {
            continue;
        }
        let base = (y as u32 * dst_w) as usize;
        for col in 0..w {
            let x = x0 + col as i32;
            if x < 0 || x >= dst_w as i32 || x < cx0 || x >= cx1 {
                continue;
            }
            let a = coverage[row * w + col] as u32;
            if a == 0 {
                continue;
            }
            let dst = buf[base + x as usize];
            let dr = (dst >> 16) & 0xff;
            let dg = (dst >> 8) & 0xff;
            let db = dst & 0xff;
            let mix = |f: u32, d: u32| ((f * a + d * (255 - a)) / 255) & 0xff;
            buf[base + x as usize] = (mix(r, dr) << 16) | (mix(g, dg) << 8) | mix(b, db);
        }
    }
}

/// Blit a colour bitmap (0xAARRGGBB pixels), clipped to a rectangle. `premul`
/// says whether the source pixels are already pre-multiplied by their alpha.
#[allow(clippy::too_many_arguments)]
fn blit_color(
    buf: &mut [u32],
    dst_w: u32,
    dst_h: u32,
    x0: i32,
    y0: i32,
    w: usize,
    h: usize,
    pixels: &[u32],
    premul: bool,
    clip: (i32, i32, i32, i32),
) {
    let (cx0, cy0, cx1, cy1) = clip;
    for row in 0..h {
        let y = y0 + row as i32;
        if y < 0 || y >= dst_h as i32 || y < cy0 || y >= cy1 {
            continue;
        }
        let base = (y as u32 * dst_w) as usize;
        for col in 0..w {
            let x = x0 + col as i32;
            if x < 0 || x >= dst_w as i32 || x < cx0 || x >= cx1 {
                continue;
            }
            let src = pixels[row * w + col];
            let a = (src >> 24) & 0xff;
            if a == 0 {
                continue;
            }
            let sr = (src >> 16) & 0xff;
            let sg = (src >> 8) & 0xff;
            let sb = src & 0xff;
            let dst = buf[base + x as usize];
            let dr = (dst >> 16) & 0xff;
            let dg = (dst >> 8) & 0xff;
            let db = dst & 0xff;
            let inv = 255 - a;
            let (or, og, ob) = if premul {
                (
                    (sr + dr * inv / 255) & 0xff,
                    (sg + dg * inv / 255) & 0xff,
                    (sb + db * inv / 255) & 0xff,
                )
            } else {
                (
                    (sr * a / 255 + dr * inv / 255) & 0xff,
                    (sg * a / 255 + dg * inv / 255) & 0xff,
                    (sb * a / 255 + db * inv / 255) & 0xff,
                )
            };
            buf[base + x as usize] = (or << 16) | (og << 8) | ob;
        }
    }
}

/// Load every face the system exposes, for use as fallbacks. Bounded so a
/// machine with hundreds of fonts does not turn one missing glyph into a
/// multi-second load; the first thirty-two are enough for a viewer.
fn system_faces() -> Vec<Face> {
    let mut db = fontdb::Database::new();
    db.load_system_fonts();
    let mut out = Vec::new();
    for info in db.faces() {
        let id = info.id;
        if let Some((data, index)) = db.with_face_data(id, |data, index| (data.to_vec(), index)) {
            if let Ok(face) = Face::new(data, index) {
                out.push(face);
            }
        }
        if out.len() >= 32 {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A renderer with no face, for the parts of layout that do not need one.
    fn fallback() -> TextRenderer {
        TextRenderer {
            face: None,
            fallbacks: Vec::new(),
        }
    }

    /// A renderer on one of the committed test faces, so a rendering assertion
    /// does not depend on what the machine happens to have installed.
    fn fixture(name: &str) -> TextRenderer {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/fonts")
            .join(name);
        let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        TextRenderer {
            face: Some(Face::new(bytes, 0).expect("the fixture font should load")),
            fallbacks: Vec::new(),
        }
    }

    /// Draw a line into a white-on-black buffer and count the pixels that got
    /// ink. This is the only assertion that proves glyphs reached the screen:
    /// a shaped line that rasterised to nothing would still measure.
    fn inked(text: &TextRenderer, sample: &str, px: f32) -> usize {
        let (w, h) = (600u32, 120u32);
        let mut buf = vec![0u32; (w * h) as usize];
        text.draw(
            &mut buf,
            w,
            h,
            8.0,
            80.0,
            sample,
            px,
            0x00FF_FFFF,
            (0, 0, w as i32, h as i32),
        );
        buf.iter().filter(|&&pixel| pixel != 0).count()
    }

    #[test]
    fn wrapping_breaks_on_words_not_characters() {
        let t = fallback();
        // The fallback metric is 0.55 * px per character, so 10px = 5.5 per char.
        let lines = t.wrap("one two three four", 10.0, 40.0);
        assert!(lines.len() > 1);
        for line in &lines {
            assert!(!line.starts_with(' '));
            assert!(!line.ends_with(' '));
        }
        assert_eq!(lines.join(" "), "one two three four");
    }

    #[test]
    fn a_word_wider_than_the_column_still_appears() {
        let t = fallback();
        let lines = t.wrap("supercalifragilistic", 10.0, 5.0);
        assert_eq!(lines, vec!["supercalifragilistic"]);
    }

    #[test]
    fn elide_shortens_only_when_it_has_to() {
        let t = fallback();
        assert_eq!(t.elide("abc", 10.0, 1000.0), "abc");
        assert!(t.elide("abcdefghij", 10.0, 20.0).ends_with('…'));
    }

    #[test]
    fn a_latin_line_is_one_run_and_costs_no_bidi_pass() {
        let runs = visual_runs("The quick brown fox");
        assert_eq!(runs.len(), 1);
        assert!(!runs[0].rtl);
        assert_eq!(runs[0].text, "The quick brown fox");
    }

    #[test]
    fn arabic_is_detected_as_right_to_left() {
        let runs = visual_runs("مرحبا");
        assert!(!runs.is_empty());
        assert!(
            runs.iter().all(|r| r.rtl),
            "Arabic must shape right-to-left"
        );
    }

    #[test]
    fn a_mixed_line_is_split_into_ordered_runs() {
        // Latin first, Arabic second: in a left-to-right paragraph the Arabic
        // run is drawn to the right of the Latin one, so it comes back second.
        let line = "hello مرحبا world";
        let runs = visual_runs(line);
        assert!(runs.len() >= 2, "expected the Arabic to be its own run");
        assert!(runs.iter().any(|r| r.rtl), "no right-to-left run found");
        assert!(runs.iter().any(|r| !r.rtl), "no left-to-right run found");
        // Every byte of the line is accounted for exactly once — the runs are a
        // partition, not a rearrangement that drops or duplicates text.
        let covered: usize = runs.iter().map(|r| r.text.len()).sum();
        assert_eq!(covered, line.len());
    }

    #[test]
    fn a_glyph_outline_fills_to_coverage() {
        // A square from (0,0) to (10,10) in y-up pixels, as a glyph would give.
        let mut path = Path::default();
        path.move_to(0.0, 0.0);
        path.line_to(10.0, 0.0);
        path.line_to(10.0, 10.0);
        path.line_to(0.0, 10.0);
        path.close();
        let image = path.fill();
        assert!(image.width >= 10 && image.height >= 10);
        assert_eq!(image.coverage.len(), (image.width * image.height) as usize);
        // The middle is solid ink, the padded border is not.
        let middle = (image.height / 2 * image.width + image.width / 2) as usize;
        assert_eq!(image.coverage[middle], 255);
        assert_eq!(image.coverage[0], 0, "the padding must stay empty");
    }

    #[test]
    fn a_glyph_with_no_outline_produces_nothing() {
        let mut path = Path::default();
        assert_eq!(path.fill().width, 0);
        path.move_to(5.0, 5.0);
        assert_eq!(path.fill().width, 0, "a single point is not a shape");
    }

    // ------------------------------------------------------- real faces

    #[test]
    fn latin_text_reaches_the_framebuffer() {
        let t = fixture("DejaVuSans-subset.ttf");
        assert!(t.is_available());
        assert!(
            t.measure("Hamburgefonstiv", 20.0) > 20.0,
            "a word must have width"
        );
        assert!(
            inked(&t, "Hamburgefonstiv", 20.0) > 200,
            "glyphs must draw ink"
        );
    }

    #[test]
    fn devanagari_reaches_the_framebuffer() {
        let t = fixture("NotoSansDevanagari.ttf");
        // नमस्ते — the salutation, and the sample the roadmap names.
        assert!(t.measure("नमस्ते", 32.0) > 30.0, "the run must have width");
        assert!(inked(&t, "नमस्ते", 32.0) > 300, "Devanagari must draw ink");
    }

    #[test]
    fn emoji_bitmap_glyphs_draw_ink() {
        let t = fixture("NotoColorEmoji-subset.ttf");
        assert!(t.is_available());
        assert!(t.measure("😀", 32.0) > 0.0, "an emoji run must have width");
        assert!(
            inked(&t, "😀🚀❤", 32.0) > 100,
            "bitmap (emoji) glyphs must draw ink"
        );
    }

    #[test]
    fn mixed_script_falls_back_to_a_face_with_the_glyph() {
        // The primary face is Latin-only; the Devanagari run must be taken
        // from the fallback face, exercising the segment_faces path.
        let primary_bytes = std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../tests/fixtures/fonts/DejaVuSans-subset.ttf"),
        )
        .unwrap();
        let fallback_bytes = std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../tests/fixtures/fonts/NotoSansDevanagari.ttf"),
        )
        .unwrap();
        let t = TextRenderer {
            face: Some(Face::new(primary_bytes, 0).expect("primary font should load")),
            fallbacks: vec![Face::new(fallback_bytes, 0).expect("fallback font should load")],
        };
        assert!(t.measure("नमस्ते", 32.0) > 30.0);
        assert!(inked(&t, "नमस्ते", 32.0) > 300);
    }

    #[test]
    fn a_devanagari_ligature_is_one_glyph_not_three_characters() {
        // क्ष is KA + VIRAMA + SSA: three characters that GSUB turns into one
        // glyph. fontdue could not do this — it mapped one character to one
        // glyph and produced three, which is exactly the bug this replaced.
        let t = fixture("NotoSansDevanagari.ttf");
        let face = t.face.as_ref().unwrap();
        let run = Run {
            text: "क्ष",
            rtl: false,
        };
        assert_eq!("क्ष".chars().count(), 3, "the fixture is the fixture");
        let (glyphs, advance) = face.shape_run(&run, 32.0);
        assert_eq!(glyphs.len(), 1, "the conjunct should be a single glyph");
        assert!(advance > 0.0);
    }

    #[test]
    fn shaping_is_not_character_by_character_metrics() {
        // What a character-to-glyph pen walk would compute: each character
        // measured on its own and summed. Shaping a conjunct must be narrower,
        // because three characters became one glyph.
        let t = fixture("NotoSansDevanagari.ttf");
        let face = t.face.as_ref().unwrap();
        let naive = face.measure("क", 32.0) + face.measure("्", 32.0) + face.measure("ष", 32.0);
        let shaped = face.measure("क्ष", 32.0);
        assert!(
            shaped < naive,
            "the conjunct ({shaped}) should be narrower than its parts ({naive})"
        );
    }
}
