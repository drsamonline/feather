//! The PDF pipeline.
//!
//! hayro is a pure-Rust, Apache/MIT rasteriser that never builds an editable
//! model of the document — which is exactly right for a viewer that must never
//! write to a file. No C toolchain, no system library, cross-compiles to
//! Windows ARM64 without a second machine.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use feather_core::{Document, DocumentError, PageSize, RenderedPage};

use hayro::hayro_interpret::{Context, Device, DrawProps, InterpreterCache, InterpreterSettings, interpret_page, kurbo, TransformExt};
use hayro::hayro_interpret::font::GlyphRun;
use hayro::hayro_interpret::hayro_cmap::BfString;
use hayro::hayro_syntax::Pdf;
use hayro::hayro_interpret::kurbo::Rect;
use feather_core::{TextLayer, Word};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{render, PixmapSettings, RenderCache, RenderSettings};

pub struct PdfDocument {
    pdf: Pdf,
    /// hayro reports page geometry while drawing, so sizes are learned on the
    /// first render of each page and remembered here.
    sizes: Mutex<HashMap<usize, PageSize>>,
}

impl PdfDocument {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, DocumentError> {
        let data = std::fs::read(path.as_ref())?;
        Self::from_bytes(data)
    }

    pub fn from_bytes(data: Vec<u8>) -> Result<Self, DocumentError> {
        let pdf = Pdf::new(data).map_err(|e| DocumentError::Decode(format!("{e:?}")))?;
        Ok(PdfDocument {
            pdf,
            sizes: Mutex::new(HashMap::new()),
        })
    }
}

impl Document for PdfDocument {
    fn page_count(&self) -> usize {
        self.pdf.pages().len()
    }

    fn page_size(&self, page: usize) -> Option<PageSize> {
        let sizes = self.sizes.lock().ok()?;
        sizes.get(&page).copied()
    }

    fn render(&self, page: usize, scale: f32) -> Result<RenderedPage, DocumentError> {
        let scale = if scale > 0.0 { scale } else { 1.0 };
        let pages = self.pdf.pages();
        let count = pages.len();
        let pdf_page = pages
            .get(page)
            .ok_or(DocumentError::OutOfRange { page, count })?;

        // 0.9 splits these: RenderSettings is about *how* to draw (interpolation,
        // hinting, glyph caching), PixmapSettings is about *what* to draw onto.
        let settings = RenderSettings::default();
        let pixmap_settings = PixmapSettings {
            x_scale: scale,
            y_scale: scale,
            bg_color: WHITE,
        };
        let interpreter = InterpreterSettings::default();
        // TODO(M1): hoist this cache into the struct — it is per-document work
        // that hayro can reuse across pages and zoom levels.
        let cache = RenderCache::new();

        let pixmap = render(
            pdf_page,
            &cache,
            &interpreter,
            &settings,
            &pixmap_settings,
        );
        let width = pixmap.width() as u32;
        let height = pixmap.height() as u32;
        let png = pixmap
            .into_png()
            .map_err(|e| DocumentError::Decode(format!("png encode failed: {e:?}")))?;

        let size = PageSize {
            width: width as f32 / scale,
            height: height as f32 / scale,
        };
        if let Ok(mut sizes) = self.sizes.lock() {
            sizes.insert(page, size);
        }

        Ok(RenderedPage {
            width,
            height,
            scale,
            png,
        })
    }

    fn text_layer(&self, page: usize) -> Option<TextLayer> {
        let pages = self.pdf.pages();
        let pdf_page = pages.get(page)?;
        let (width, height) = pdf_page.render_dimensions();
        let initial = pdf_page.initial_transform(true).to_kurbo();
        let target = Rect::new(0.0, 0.0, width as f64, height as f64);
        let cache = InterpreterCache::new();
        let mut ctx = Context::new(initial, target, &cache, pdf_page.xref(), InterpreterSettings::default());
        let mut device = TextExtractor::new();
        interpret_page(pdf_page, &mut ctx, &mut device);
        Some(device.finish())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn minimal_pdf_text() {
        let doc = PdfDocument::from_bytes(std::fs::read("../../tests/fixtures/minimal.pdf").unwrap()).unwrap();
        let layer = doc.text_layer(0).unwrap();
        for w in &layer.words {
            eprintln!("WORD: {:?} x={} y={} w={} h={}", w.text, w.x, w.y, w.width, w.height);
        }
        assert!(!layer.is_empty());
    }
}

struct GlyphInfo {
    text: String,
    x: f64,
    y: f64,
    xscale: f64,
    advance: f64,
}

struct TextExtractor {
    glyphs: Vec<GlyphInfo>,
}

impl TextExtractor {
    fn new() -> Self {
        TextExtractor { glyphs: Vec::new() }
    }

    fn finish(self) -> TextLayer {
        let mut words = Vec::new();
        let n = self.glyphs.len();
        let mut in_word = false;
        let mut word_start = 0usize;
        let mut idx = 0usize;
        while idx < n {
            let is_space = self.glyphs[idx].text.trim().is_empty();
            if is_space {
                if in_word {
                    let slice = &self.glyphs[word_start..idx];
                    if !slice.is_empty() {
                        words.push(make_word(slice));
                    }
                    in_word = false;
                }
                idx += 1;
                continue;
            }
            // Break a word when the glyph is on a different line or moves
            // backwards (a new text run / new line), so words never span lines.
            if in_word {
                let prev = &self.glyphs[idx - 1];
                let cur = &self.glyphs[idx];
                let same_line = (prev.y - cur.y).abs() < (prev.xscale.abs() * 1000.0).max(1.0) * 0.6;
                if !same_line || cur.x + 0.5 < prev.x {
                    let slice = &self.glyphs[word_start..idx];
                    if !slice.is_empty() {
                        words.push(make_word(slice));
                    }
                    word_start = idx;
                    in_word = true;
                    idx += 1;
                    continue;
                }
            }
            if !in_word {
                in_word = true;
                word_start = idx;
            }
            idx += 1;
        }
        if in_word {
            let slice = &self.glyphs[word_start..n];
            if !slice.is_empty() {
                words.push(make_word(slice));
            }
        }
        TextLayer { words }
    }
}

fn make_word(slice: &[GlyphInfo]) -> Word {
    let text: String = slice.iter().map(|g| g.text.clone()).collect();
    let x0 = slice[0].x;
    let baseline = slice[0].y;
    let font_px = (slice[0].xscale.abs() * 1000.0).max(1.0);
    let last = &slice[slice.len() - 1];
    let width = (last.x + last.advance) - x0;
    let top = baseline - font_px * 0.78;
    let height = font_px * 1.1;
    Word {
        text,
        x: x0 as f32,
        y: top as f32,
        width: width.max(1.0) as f32,
        height: height as f32,
    }
}

impl<'a> Device<'a> for TextExtractor {
    fn draw_path(&mut self, _: &hayro::hayro_interpret::kurbo::BezPath, _: DrawProps<'a>, _: &hayro::hayro_interpret::DrawMode) {}
    fn push_clip_path(&mut self, _: &hayro::hayro_interpret::ClipPath) {}
    fn push_transparency_group(&mut self, _: f32, _: Option<hayro::hayro_interpret::SoftMask<'a>>, _: hayro::hayro_interpret::BlendMode) {}
    fn draw_glyph_run(&mut self, glyph_run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, _draw_mode: &hayro::hayro_interpret::DrawMode) {
        use hayro::hayro_interpret::font::Glyph as HGlyph;
        let t0 = props.transform;
        for pg in glyph_run.glyphs() {
            let unicode = pg.as_unicode();
            let text = match unicode {
                Some(BfString::Char(c)) => c.to_string(),
                Some(BfString::String(s)) => s,
                None => String::new(),
            };
            let gtransform = t0 * pg.transform();
            let coeffs = gtransform.as_coeffs();
            let x = coeffs[4];
            let y = coeffs[5];
            let xscale = coeffs[0];
            let advance = match &**pg {
                HGlyph::Outline(o) => o.advance_width().unwrap_or(0.0) as f64,
                HGlyph::Type3(_) => 0.0,
            } * xscale.abs();
            self.glyphs.push(GlyphInfo {
                text,
                x,
                y,
                xscale,
                advance,
            });
        }
    }
    fn draw_image(&mut self, _: hayro::hayro_interpret::Image<'a, '_>, _: hayro::hayro_interpret::ImageDrawProps<'a>) {}
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}
