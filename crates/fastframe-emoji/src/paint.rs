//! Emoji inside egui text: each cluster is laid out as one transparent
//! placeholder glyph and painted over with its picture. From ZapFast's
//! `src/emoji.rs`.
//!
//! Selecting and copying work on the placeholders: the galley holds one
//! [`PLACEHOLDER`] per emoji, and the app keeps the `placements` that
//! [`append`] returns to turn each back into its cluster.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};

use egui::text::LayoutJob;
use egui::{
    Color32, ColorImage, Pos2, Rect, Stroke, TextFormat, TextureHandle, TextureId, TextureOptions,
    Vec2,
};

use crate::segment::{Piece, pieces};
use crate::{Picture, available, get};

/// The glyph laid out in each emoji's place: a full square, drawn
/// transparent.
pub const PLACEHOLDER: char = '\u{2B1B}';

/// The shortest picture drawn, in pixels: a tooltip's emoji at a scale of
/// one is about this tall.
const MIN_HEIGHT: u32 = 12;

/// The tallest picture drawn, in pixels: Apple's cell at its largest strike
/// (160 ppem, 1.3125 em) is 210, Noto's (136 ppem, 1.17 em) 159, so beyond
/// this a font has no more detail to give and the GPU scales it up.
const MAX_HEIGHT: u32 = 256;

/// The painted emoji's side, relative to the row height of the text beside
/// it.
const EMOJI_SIDE: f32 = 1.08;

/// How many pixels tall to draw the picture painted over a placeholder of
/// `size` points at `pixels_per_point`: the height [`fit`] paints a picture
/// `aspect` times as wide as tall, in pixels, so the GPU shows it pixel for
/// pixel instead of scaling one size up into a blur (a large emoji, or any
/// on a high-density display) or down into jagged edges (small text).
#[must_use]
pub(crate) fn picture_height(size: egui::Vec2, aspect: f32, pixels_per_point: f32) -> u32 {
    let shown = (size.y * EMOJI_SIDE).min(size.x / aspect.max(f32::EPSILON));
    let pixels = shown * pixels_per_point;
    if !pixels.is_finite() || pixels <= 0.0 {
        return MIN_HEIGHT;
    }
    (pixels.ceil() as u32).clamp(MIN_HEIGHT, MAX_HEIGHT)
}

/// A cluster and the height in pixels its picture is drawn at.
type Key = (String, u32);

/// Each atlas page's width, and the most a page grows to: room for 156 of
/// Noto's 72-pixel pictures, four megabytes of texture.
const PAGE_SIDE: usize = 1024;

/// The first page's height: three shelves of 72-pixel pictures, one
/// megabyte, enough for the emoji of most screens. Each later page is twice
/// as tall as the one before, up to [`PAGE_SIDE`]. A page is uploaded whole
/// when it is made, so a full-size first page cost four megabytes of the
/// window's memory for the few emoji a chat shows.
const FIRST_PAGE_HEIGHT: usize = 256;

/// Transparent pixels between pictures on a page, so filtering at one
/// picture's edge never reaches the next.
const GAP: usize = 2;

/// Where a picture is painted from: its atlas page, its place there, and its
/// size in pixels.
///
/// Pictures share pages so that emoji painted one after another share a
/// texture too, and egui draws them in one call: the emoji picker drew
/// each of its hundreds separately, between the text around them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Sprite {
    pub(crate) id: TextureId,
    pub(crate) uv: Rect,
    pub(crate) size: Vec2,
}

impl Sprite {
    /// A picture filling its own texture.
    #[cfg(test)]
    pub(crate) fn whole(id: TextureId, size: Vec2) -> Self {
        Self {
            id,
            uv: Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
            size,
        }
    }
}

/// One atlas texture, [`PAGE_SIDE`] wide, filled a shelf at a time, left to
/// right.
struct Page {
    texture: TextureHandle,
    height: usize,
    /// Where the next picture goes, and how tall the shelf it is on is.
    x: usize,
    y: usize,
    shelf: usize,
}

impl Page {
    /// Room for a picture of `width` by `height`: where it goes, or `None`
    /// when the page is full.
    fn place(&mut self, width: usize, height: usize) -> Option<[usize; 2]> {
        if self.x + width > PAGE_SIDE {
            self.y += self.shelf + GAP;
            self.x = 0;
            self.shelf = 0;
        }
        if self.x + width > PAGE_SIDE || self.y + height > self.height {
            return None;
        }
        let at = [self.x, self.y];
        self.x += width + GAP;
        self.shelf = self.shelf.max(height);
        Some(at)
    }
}

/// Pictures uploaded to one egui context, and those on their way.
#[derive(Clone, Default)]
struct Cache(Arc<Mutex<Textures>>);

#[derive(Default)]
struct Textures {
    /// A picture per cluster and height, or `None` when no font draws it.
    ready: HashMap<Key, Option<Sprite>>,
    /// Pictures queued to the worker.
    pending: HashSet<Key>,
    /// Pictures the worker finished, to upload in the next frame.
    arrived: Vec<(Key, Option<Picture>)>,
    /// The atlas pages, the last one being filled.
    pages: Vec<Page>,
}

impl Cache {
    fn of(ctx: &egui::Context) -> Self {
        ctx.data_mut(|data| {
            data.get_temp_mut_or_default::<Cache>(egui::Id::unique("fastframe-emoji"))
                .clone()
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Textures> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// A picture on its way from the worker.
struct Job {
    key: Key,
    ctx: egui::Context,
    cache: Cache,
}

/// The worker that draws pictures, started on first use. One thread keeps
/// DirectWrite's per-thread factories to one set, and a burst of new emoji
/// (a picker opening) queues rather than competing for the processor.
fn worker() -> Option<&'static Mutex<mpsc::Sender<Job>>> {
    static WORKER: OnceLock<Option<Mutex<mpsc::Sender<Job>>>> = OnceLock::new();
    WORKER
        .get_or_init(|| {
            let (sender, receiver) = mpsc::channel::<Job>();
            std::thread::Builder::new()
                .name("emoji-pictures".into())
                .spawn(move || {
                    while let Ok(job) = receiver.recv() {
                        let (cluster, height) = &job.key;
                        let picture = get().render(cluster, *height);
                        job.cache.lock().arrived.push((job.key, picture));
                        job.ctx.request_repaint();
                    }
                })
                .inspect_err(|error| log::warn!("cannot start the emoji worker: {error}"))
                .ok()?;
            Some(Mutex::new(sender))
        })
        .as_ref()
}

/// Copies a picture into the atlas, on a new page when the last is full.
fn upload(
    ctx: &egui::Context,
    textures: &mut Textures,
    picture: Option<Picture>,
) -> Option<Sprite> {
    let picture = picture?;
    let [width, height] = picture.size;
    if width == 0 || height == 0 || width > PAGE_SIDE || height > PAGE_SIDE {
        return None;
    }
    let place = textures
        .pages
        .last_mut()
        .and_then(|page| page.place(width, height));
    let at = match place {
        Some(at) => at,
        None => {
            let grown = FIRST_PAGE_HEIGHT << textures.pages.len().min(2);
            let page_height = grown.max(height.next_power_of_two()).min(PAGE_SIDE);
            let blank = ColorImage::filled([PAGE_SIDE, page_height], Color32::TRANSPARENT);
            let name = format!("emoji-atlas-{}", textures.pages.len());
            let mut page = Page {
                texture: ctx.load_texture(name, blank, TextureOptions::LINEAR),
                height: page_height,
                x: 0,
                y: 0,
                shelf: 0,
            };
            let at = page.place(width, height)?;
            textures.pages.push(page);
            at
        }
    };
    let page = textures.pages.last_mut()?;
    let image = ColorImage::from_rgba_premultiplied(picture.size, &picture.rgba);
    page.texture.set_partial(at, image, TextureOptions::LINEAR);
    let (across, down) = (PAGE_SIDE as f32, page.height as f32);
    let min = Pos2::new(at[0] as f32 / across, at[1] as f32 / down);
    Some(Sprite {
        id: page.texture.id(),
        uv: Rect::from_min_size(min, Vec2::new(width as f32 / across, height as f32 / down)),
        size: Vec2::new(width as f32, height as f32),
    })
}

/// The cluster's picture drawn `height` pixels tall (see
/// [`picture_height`]): `Some(Some)` ready, `Some(None)` no font draws it,
/// `None` on its way.
pub(crate) fn texture(ctx: &egui::Context, cluster: &str, height: u32) -> Option<Option<Sprite>> {
    let cache = Cache::of(ctx);
    let mut textures = cache.lock();
    for (arrived, picture) in std::mem::take(&mut textures.arrived) {
        textures.pending.remove(&arrived);
        let sprite = upload(ctx, &mut textures, picture);
        textures.ready.insert(arrived, sprite);
    }
    let key = (cluster.to_owned(), height);
    if let Some(known) = textures.ready.get(&key) {
        return Some(*known);
    }
    let emoji = get();
    if emoji.synchronous {
        let sprite = upload(ctx, &mut textures, emoji.render(cluster, height));
        textures.ready.insert(key, sprite);
        return Some(sprite);
    }
    queue(ctx, &cache, &mut textures, key);
    None
}

fn queue(ctx: &egui::Context, cache: &Cache, textures: &mut Textures, key: Key) {
    if textures.ready.contains_key(&key) || textures.pending.contains(&key) {
        return;
    }
    let Some(worker) = worker() else {
        textures.ready.insert(key, None);
        return;
    };
    let job = Job {
        key: key.clone(),
        ctx: ctx.clone(),
        cache: cache.clone(),
    };
    let sent = worker
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .send(job)
        .is_ok();
    if sent {
        textures.pending.insert(key);
    } else {
        textures.ready.insert(key, None);
    }
}

/// Queues pictures of these clusters, for text in `font`, to be drawn off
/// the interface thread ahead of the frame that shows them: the first page
/// of an emoji picker, say. Pictures already drawn or queued are skipped.
///
/// Pictures are drawn at the size they are shown, in pixels, so `font` must
/// be the one the clusters are laid out in, and the context's scale factor
/// the one they are painted at.
pub fn prewarm<'a>(
    ctx: &egui::Context,
    clusters: impl IntoIterator<Item = &'a str>,
    font: &egui::FontId,
) {
    if !available() || get().synchronous {
        return;
    }
    let row = ctx.fonts_mut(|fonts| fonts.row_height(font));
    let aspect = get().aspect();
    // The placeholder `append` lays out: a row tall, as wide as the picture.
    let placeholder = egui::vec2(row * EMOJI_SIDE * aspect.min(1.0), row);
    let height = picture_height(placeholder, aspect, ctx.pixels_per_point());
    let cache = Cache::of(ctx);
    let mut textures = cache.lock();
    for cluster in clusters {
        queue(ctx, &cache, &mut textures, (cluster.to_owned(), height));
    }
}

/// The invisible placeholder's format for emoji beside text in `format`.
///
/// The placeholder is scaled to be exactly as wide as the picture painted
/// over it (the emoji font's cell, [`EMOJI_SIDE`] rows tall, or as wide as
/// it is tall when the cell is wider), so the emoji keeps the spaces on
/// either side, and its line height is pinned so the row is no taller than
/// plain text.
fn placeholder(ui: &egui::Ui, format: &TextFormat) -> TextFormat {
    let (row_height, width) = ui.fonts_mut(|fonts| {
        let shaped = fonts.layout_no_wrap(
            PLACEHOLDER.to_string(),
            format.font_id.clone(),
            Color32::TRANSPARENT,
        );
        (fonts.row_height(&format.font_id), shaped.size().x)
    });
    let mut hidden = format.clone();
    hidden.color = Color32::TRANSPARENT;
    hidden.underline = Stroke::NONE;
    hidden.strikethrough = Stroke::NONE;
    if width > 0.0 {
        hidden.font_id.size *= row_height * EMOJI_SIDE * get().aspect().min(1.0) / width;
    }
    hidden.line_height = Some(format.line_height.unwrap_or(row_height));
    hidden
}

/// Appends `text` to `job` in `format`, with a placeholder for each emoji,
/// and pushes each emoji's cluster onto `placements`. Returns how many
/// characters were appended.
///
/// Without a colour emoji font the text is appended as it is.
pub fn append(
    ui: &egui::Ui,
    job: &mut LayoutJob,
    placements: &mut Vec<String>,
    text: &str,
    format: &TextFormat,
) -> usize {
    let start = job.text.len();
    if !available() {
        job.append(text, 0.0, format.clone());
        return job.text[start..].chars().count();
    }
    let mut hidden = None;
    for piece in pieces(text) {
        match piece {
            Piece::Text(run) => job.append(run, 0.0, format.clone()),
            Piece::Emoji(cluster) => {
                let hidden = hidden.get_or_insert_with(|| placeholder(ui, format));
                job.append(&PLACEHOLDER.to_string(), 0.0, hidden.clone());
                placements.push(cluster.to_owned());
            }
        }
    }
    job.text[start..].chars().count()
}

/// Paints one emoji's picture into `rect`, centred: its cell a little taller
/// than the rectangle, or smaller to fit the rectangle's width.
///
/// A picture not drawn yet is queued to a worker thread and this frame
/// leaves the transparent placeholder; the worker asks for a repaint when it
/// is ready. A cluster no font draws is painted as text.
pub fn paint_cluster(ui: &egui::Ui, cluster: &str, rect: Rect) {
    let painter = ui.painter();
    let height = picture_height(rect.size(), get().aspect(), ui.ctx().pixels_per_point());
    match texture(ui.ctx(), cluster, height) {
        Some(Some(sprite)) => {
            let pixels_per_point = ui.ctx().pixels_per_point();
            let image_rect = snap(place(rect, sprite.size, pixels_per_point), pixels_per_point);
            painter.image(sprite.id, image_rect, sprite.uv, Color32::WHITE);
        }
        Some(None) => {
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                cluster,
                egui::FontId::proportional(rect.height() * 0.8),
                ui.visuals().text_color(),
            );
        }
        None => {}
    }
}

/// Where a picture of `size` is painted for the placeholder `rect`: its
/// height [`EMOJI_SIDE`] times the row's, unless that makes it wider than
/// the rectangle, centred a little below the row's middle.
pub(crate) fn fit(rect: Rect, size: egui::Vec2) -> Rect {
    if size.x <= 0.0 || size.y <= 0.0 {
        return Rect::from_center_size(rect.center(), egui::Vec2::ZERO);
    }
    let scale = (rect.width() / size.x).min(rect.height() * EMOJI_SIDE / size.y);
    Rect::from_center_size(
        rect.center() + egui::vec2(0.0, rect.height() * 0.02),
        size * scale,
    )
}

/// Where a picture `pixels` in size is painted for the placeholder `rect`:
/// where [`fit`] puts it, at exactly its own size when that is within a
/// pixel of the fitted one (as [`picture_height`] makes it), so each of its
/// pixels lands on one of the screen's.
pub(crate) fn place(rect: Rect, pixels: egui::Vec2, pixels_per_point: f32) -> Rect {
    let fitted = fit(rect, pixels);
    let own = pixels / pixels_per_point;
    if (fitted.height() - own.y).abs() * pixels_per_point <= 1.0 {
        Rect::from_center_size(fitted.center(), own)
    } else {
        fitted
    }
}

/// `rect` moved onto the screen's pixel grid, its size kept, so a picture
/// painted at its own size is not resampled between pixels.
pub(crate) fn snap(rect: Rect, pixels_per_point: f32) -> Rect {
    let min = (rect.min.to_vec2() * pixels_per_point).round() / pixels_per_point;
    Rect::from_min_size(min.to_pos2(), rect.size())
}

/// Lays text out for a text editor without changing character offsets: the
/// emoji keep their characters, drawn transparent, and come back as
/// `(first character, character count, cluster)` for [`paint_cluster`].
#[must_use]
pub fn editor_job(text: &str, format: &TextFormat) -> (LayoutJob, Vec<(usize, usize, String)>) {
    let mut job = LayoutJob::default();
    let mut clusters = Vec::new();
    if !available() {
        job.append(text, 0.0, format.clone());
        return (job, clusters);
    }
    let mut at = 0usize;
    for piece in pieces(text) {
        match piece {
            Piece::Text(run) => {
                job.append(run, 0.0, format.clone());
                at += run.chars().count();
            }
            Piece::Emoji(cluster) => {
                let mut hidden = format.clone();
                hidden.color = Color32::TRANSPARENT;
                job.append(cluster, 0.0, hidden);
                let length = cluster.chars().count();
                clusters.push((at, length, cluster.to_owned()));
                at += length;
            }
        }
    }
    (job, clusters)
}

/// Paints the pictures over a galley laid out with [`append`], placed at
/// `origin`.
pub fn paint(ui: &egui::Ui, galley: &egui::Galley, origin: Pos2, placements: &[String]) {
    if placements.is_empty() {
        return;
    }
    for (rect, cluster) in placeholder_rects(galley).zip(placements) {
        paint_cluster(ui, cluster, rect.translate(origin.to_vec2()));
    }
}

/// The placeholders' rectangles in logical order, relative to the galley.
/// Reordering right-to-left runs moves glyphs with their mesh, which keeps
/// each glyph's original vertex offset, so sorting by it restores the order
/// of `placements`.
pub fn placeholder_rects(galley: &egui::Galley) -> impl Iterator<Item = Rect> + '_ {
    galley.rows.iter().flat_map(|row| {
        let mut placeholders: Vec<_> = row
            .glyphs
            .iter()
            .filter(|glyph| glyph.chr == PLACEHOLDER)
            .collect();
        placeholders.sort_by_key(|glyph| glyph.first_vertex);
        // The placeholder is set larger than the text, so its own glyph box
        // is taller than the row. Paint over its advance at the row's height.
        placeholders.into_iter().map(move |glyph| {
            Rect::from_min_max(
                Pos2::new(glyph.pos.x, 0.0),
                Pos2::new(glyph.max_x(), row.size.y),
            )
            .translate(row.pos.to_vec2())
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EmojiSetup;

    /// The process-wide setup every egui test here shares: the Noto
    /// subset, drawn inside the frame.
    fn install() {
        EmojiSetup::default()
            .system(false)
            .bundled(crate::font::tests::NOTO_SUBSET)
            .synchronous(true)
            .install();
        assert!(available());
    }

    fn format() -> TextFormat {
        TextFormat::simple(egui::FontId::proportional(14.0), Color32::WHITE)
    }

    #[test]
    fn placeholders_line_up_with_placements() {
        install();
        let ctx = egui::Context::default();
        let mut job = LayoutJob::default();
        let mut placements = Vec::new();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let added = append(ui, &mut job, &mut placements, "a 😀 b 👍🏽", &format());
            assert_eq!(added, 7);
        });
        output.textures_delta.clear();
        assert_eq!(placements, vec!["😀".to_owned(), "👍🏽".to_owned()]);
        assert_eq!(job.text, format!("a {PLACEHOLDER} b {PLACEHOLDER}"));
    }

    #[test]
    fn an_editor_job_keeps_the_text_and_places_the_emoji() {
        install();
        let text = "hi 😊 and 👍🏽!";
        let (job, clusters) = editor_job(text, &format());
        assert_eq!(job.text, text, "the galley must mirror the buffer");
        assert_eq!(clusters.len(), 2);
        for (start, length, cluster) in &clusters {
            assert_eq!(
                text.chars().skip(*start).take(*length).collect::<String>(),
                *cluster
            );
        }
    }

    #[test]
    fn pictures_are_painted_over_the_placeholders() {
        install();
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let mut job = LayoutJob::default();
            let mut placements = Vec::new();
            append(ui, &mut job, &mut placements, "x 😀 y", &format());
            let galley = ui.fonts_mut(|fonts| fonts.layout_job(job));
            let rects: Vec<Rect> = placeholder_rects(&galley).collect();
            assert_eq!(rects.len(), 1);
            let row_height = galley.rows[0].size.y;
            assert!((rects[0].height() - row_height).abs() < 0.01);
            // As wide as the picture painted over it.
            assert!((rects[0].width() - row_height * EMOJI_SIDE).abs() < 1.0);
            paint(ui, &galley, Pos2::ZERO, &placements);
        });
        let uploaded = output
            .textures_delta
            .set
            .values()
            .flatten()
            .any(|delta| delta.image.height() > 0);
        assert!(uploaded, "the picture was uploaded in the first frame");
        output.textures_delta.clear();
    }

    #[test]
    fn pictures_are_drawn_at_the_size_they_are_shown() {
        // A square picture over a 20-point row is 21.6 points tall: 22
        // pixels at a scale of one, 44 at two, never fewer than it covers.
        let square = egui::vec2(21.6, 20.0);
        assert_eq!(picture_height(square, 1.0, 1.0), 22);
        assert_eq!(picture_height(square, 1.0, 2.0), 44);
        assert_eq!(picture_height(square, 1.0, 1.25), 27);
        // Noto's cell, a little wider than tall, takes the placeholder's
        // width and is that much shorter; Apple's narrow one its height.
        assert_eq!(picture_height(square, 77.0 / 72.0, 2.0), 41);
        assert_eq!(
            picture_height(egui::vec2(16.5, 20.0), 160.0 / 210.0, 2.0),
            44
        );
        for (row, aspect, pixels_per_point) in [
            (14.0, 1.0, 1.0),
            (40.0, 1.07, 1.5),
            (43.2, 0.76, 2.0),
            (55.0, 1.07, 3.0),
        ] {
            let placeholder = egui::vec2(row * EMOJI_SIDE * f32::min(aspect, 1.0), row);
            let height = picture_height(placeholder, aspect, pixels_per_point);
            let shown = fit(
                Rect::from_min_size(Pos2::ZERO, placeholder),
                egui::vec2(aspect, 1.0),
            )
            .height()
                * pixels_per_point;
            assert!(
                height as f32 >= shown - 0.01 && (height as f32) < shown + 1.0,
                "{row} at {pixels_per_point}: {height} for {shown}"
            );
        }
        // Tiny or broken sizes get a picture still; huge ones stop where the
        // fonts have no more detail.
        assert_eq!(picture_height(egui::Vec2::ZERO, 1.0, 1.0), MIN_HEIGHT);
        assert_eq!(picture_height(egui::Vec2::NAN, 1.0, 1.0), MIN_HEIGHT);
        assert_eq!(
            picture_height(egui::vec2(500.0, 400.0), 1.0, 2.0),
            MAX_HEIGHT
        );
    }

    /// The uploaded pictures' heights in `output`, emptying it.
    /// The heights of the pictures this frame put on atlas pages: a page's
    /// own blank upload is not a picture.
    fn uploaded_heights(output: &mut egui::FullOutput) -> Vec<usize> {
        let heights = output
            .textures_delta
            .set
            .iter()
            .filter(|(id, _)| **id != egui::TextureId::default())
            .flat_map(|(_, deltas)| {
                deltas
                    .iter()
                    .filter(|delta| delta.pos.is_some())
                    .map(|delta| delta.image.height())
            })
            .collect();
        output.textures_delta.clear();
        heights
    }

    #[test]
    fn a_picture_drawn_at_its_size_lands_on_whole_pixels() {
        let row = Rect::from_min_size(Pos2::new(10.3, 7.7), egui::vec2(22.0, 20.0));
        let aspect = 77.0 / 72.0;
        let height = picture_height(row.size(), aspect, 2.0);
        let pixels = egui::vec2((height as f32 * aspect).round(), height as f32);
        let placed = snap(place(row, pixels, 2.0), 2.0);
        assert_eq!(placed.size() * 2.0, pixels, "one texel per pixel");
        for corner in [placed.min.x, placed.min.y] {
            assert_eq!((corner * 2.0).fract(), 0.0, "{placed:?}");
        }
        assert!((placed.center() - fit(row, pixels).center()).length() < 0.5);
        assert!((placed.height() - fit(row, pixels).height()).abs() < 0.5);
        // A picture squeezed into a narrow editor glyph is shrunk to fit.
        let narrow = row.with_max_x(row.min.x + 8.0);
        assert_eq!(place(narrow, pixels, 2.0), fit(narrow, pixels));
    }

    #[test]
    fn a_large_emoji_on_a_dense_display_is_drawn_pixel_for_pixel() {
        install();
        let ctx = egui::Context::default();
        // A big emoji in an emoji-only message: a 48-point row, on a display
        // with two pixels per point, is painted 104 pixels tall. A picture
        // drawn smaller and scaled up by the GPU is blurred (issue
        // crmne/zapfast#1440).
        let row = Rect::from_min_size(Pos2::ZERO, egui::vec2(52.0, 48.0));
        let input = |pixels_per_point: f32| {
            let mut input = egui::RawInput::default();
            input
                .viewports
                .entry(egui::ViewportId::ROOT)
                .or_default()
                .native_pixels_per_point = Some(pixels_per_point);
            input
        };
        let mut shown = 0.0;
        let mut output = ctx.run_ui(input(2.0), |ui| {
            // The bundled subset's cell.
            let aspect = get().aspect();
            let painted = fit(row, egui::vec2(aspect, 1.0));
            shown = painted.height() * ui.ctx().pixels_per_point();
            paint_cluster(ui, "😀", row);
        });
        let heights = uploaded_heights(&mut output);
        assert_eq!(heights.len(), 1, "{heights:?}");
        assert!(
            heights[0] as f32 >= shown && (heights[0] as f32) < shown + 1.0,
            "drawn {} pixels tall, shown {shown}",
            heights[0]
        );
        // The same emoji at a scale of one is a picture of its own, half as
        // tall, and the first is kept.
        let mut output = ctx.run_ui(input(1.0), |ui| paint_cluster(ui, "😀", row));
        assert_eq!(
            uploaded_heights(&mut output),
            vec![picture_height(row.size(), get().aspect(), 1.0) as usize]
        );
        let mut output = ctx.run_ui(input(2.0), |ui| paint_cluster(ui, "😀", row));
        assert!(uploaded_heights(&mut output).is_empty());
    }

    #[test]
    fn pictures_share_atlas_pages_until_one_is_full() {
        let ctx = egui::Context::default();
        let mut textures = Textures::default();
        let noto = || {
            Some(Picture {
                size: [77, 72],
                rgba: vec![255; 77 * 72 * 4],
            })
        };
        let first = upload(&ctx, &mut textures, noto()).expect("placed");
        let second = upload(&ctx, &mut textures, noto()).expect("placed");
        assert_eq!(first.id, second.id, "painted one after another in one call");
        assert_eq!(
            textures.pages[0].height, FIRST_PAGE_HEIGHT,
            "a small first page"
        );
        assert!(
            !first
                .uv
                .intersects(second.uv.expand(0.5 / PAGE_SIDE as f32))
        );
        assert_eq!(first.size, egui::vec2(77.0, 72.0));
        let per_shelf = (PAGE_SIDE + GAP) / (77 + GAP);
        let shelves = (FIRST_PAGE_HEIGHT + GAP) / (72 + GAP);
        for _ in 2..per_shelf * shelves {
            let placed = upload(&ctx, &mut textures, noto()).expect("placed");
            assert_eq!(placed.id, first.id);
            assert!(placed.uv.max.x <= 1.0 && placed.uv.max.y <= 1.0);
        }
        let next = upload(&ctx, &mut textures, noto()).expect("on a new page");
        assert_ne!(next.id, first.id);
        assert_eq!(textures.pages.len(), 2);
        assert_eq!(
            textures.pages[1].height,
            FIRST_PAGE_HEIGHT * 2,
            "each twice as tall"
        );
        // A page grows no taller than it is wide, and a picture taller than
        // a small page still gets one that holds it.
        for _ in 0..2000 {
            upload(&ctx, &mut textures, noto()).expect("placed");
        }
        assert!(textures.pages.iter().all(|page| page.height <= PAGE_SIDE));
        assert_eq!(
            textures.pages.last().map(|page| page.height),
            Some(PAGE_SIDE)
        );
        let tall = Picture {
            size: [256, 256],
            rgba: vec![255; 256 * 256 * 4],
        };
        assert!(upload(&ctx, &mut Textures::default(), Some(tall)).is_some());
        assert!(upload(&ctx, &mut textures, None).is_none());
        output_cleared(&ctx);
    }

    /// Drops what the uploads above queued for the renderer.
    fn output_cleared(ctx: &egui::Context) {
        let mut output = ctx.run_ui(egui::RawInput::default(), |_| {});
        output.textures_delta.clear();
    }

    #[test]
    fn pictures_fill_their_placeholder() {
        let row = Rect::from_min_size(Pos2::ZERO, egui::vec2(20.0, 20.0));
        // Noto's cell, a little wider than tall, in a square placeholder.
        let wide = fit(
            row.with_max_x(row.height() * EMOJI_SIDE),
            egui::vec2(77.0, 72.0),
        );
        assert!((wide.width() - row.height() * EMOJI_SIDE).abs() < 0.01);
        assert!(wide.height() < wide.width());
        // Apple's, 160 by 210, in a placeholder as narrow as the cell.
        let aspect = 160.0 / 210.0;
        let narrow = row.with_max_x(row.height() * EMOJI_SIDE * aspect);
        let apple = fit(narrow, egui::vec2(160.0, 210.0));
        assert!((apple.height() - row.height() * EMOJI_SIDE).abs() < 0.01);
        assert!((apple.width() - narrow.width()).abs() < 0.01);
        assert!((apple.center().x - narrow.center().x).abs() < 0.01);
        // An editor's glyph box narrower than the cell shrinks the picture.
        let squeezed = fit(row.with_max_x(10.0), egui::vec2(160.0, 210.0));
        assert!((squeezed.width() - 10.0).abs() < 0.01);
        assert!(fit(row, egui::Vec2::ZERO).area() == 0.0);
    }

    #[test]
    fn a_cluster_no_font_draws_is_painted_as_text() {
        install();
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            assert!(matches!(texture(ui.ctx(), "🦖", 22), Some(None)));
            paint_cluster(
                ui,
                "🦖",
                Rect::from_min_size(Pos2::ZERO, egui::vec2(20.0, 20.0)),
            );
        });
        output.textures_delta.clear();
    }
}
