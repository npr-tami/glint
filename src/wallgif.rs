//! A skin's wallpaper that is an animated GIF (thumbs.rs reads its first frame as the still
//! picture; this plays the rest).
//!
//! Memory: the frames are not all kept. One thread reads them one at a time, in turn, and keeps
//! only the GIF's canvas and the next frame (whose pixels go to the graphics card once it has been
//! drawn). So a long GIF takes no more memory than a short one: about three pictures of its size. A GIF bigger than
//! [`MAX_CANVAS`] pixels shows as a still picture. A blurred one is read smaller (a blur has no
//! detail to keep), which also keeps blurring each frame quick.
//!
//! It plays only while Glint is the app in front ([`set_playing`], from WM_ACTIVATEAPP) and the
//! window isn't minimised (window.rs only asks for the next frame then). Paused, it stops on the
//! frame it was on, and nothing is read or drawn until it plays again.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows::core::{w, Interface, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, HWND};
use windows::Win32::Storage::FileSystem::{CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING};
use windows::Win32::Graphics::Gdi::InvalidateRect;
use windows::Win32::Graphics::Imaging::{
    GUID_WICPixelFormat32bppPBGRA, IWICBitmapDecoder, IWICBitmapSource, IWICImagingFactory, IWICMetadataQueryReader,
    WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToUInt32, PROPVARIANT};

use crate::anim::{delay_ms, disposal_of, Composer, Patch};
use crate::folder::wide_path;
use crate::shell::{self, ComGuard};
use crate::thumbs::{self, Picture};

/// A GIF canvas with more pixels than this (3840 x 2160) isn't played: it shows as a still picture.
pub const MAX_CANVAS: u64 = 3840 * 2160;

/// What plays now (None: nothing, or a still picture).
struct Play {
    /// Which start this is (a newer start or `stop` ends the thread of an older one).
    gen: u64,
    /// The frame on screen (None: still the first frame, thumbs.rs's still picture).
    current: Option<Arc<Picture>>,
    /// The next frame, ready, and how long it stays.
    next: Option<(Arc<Picture>, u32)>,
    /// When the frame on screen is done (None: paused, or not started).
    due: Option<Instant>,
    /// Paused: how long the frame on screen still had to go (milliseconds).
    left: u32,
}

static STATE: Mutex<Option<Play>> = Mutex::new(None);
/// The thread waits on this for room for the next frame (or for being let go).
static ROOM: Condvar = Condvar::new();
static GEN: AtomicU64 = AtomicU64::new(0);
/// Glint is the app in front (WM_ACTIVATEAPP).
static PLAYING: AtomicBool = AtomicBool::new(false);

fn state() -> std::sync::MutexGuard<'static, Option<Play>> {
    STATE.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// How many frames the picture at `path` has, when it is a GIF (None: it isn't one, or WIC can't
/// read it). Read from the file's frames list, nothing decoded.
pub fn gif_frames(wic: &IWICImagingFactory, path: &str) -> Option<u32> {
    if !crate::folder::extension(crate::folder::file_name(path)).eq_ignore_ascii_case("gif") {
        return None;
    }
    let wide = wide_path(path);
    // SAFETY: the name buffer outlives the call; WIC objects are owned wrappers.
    unsafe {
        let decoder = wic.CreateDecoderFromFilename(PCWSTR(wide.as_ptr()), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand).ok()?;
        decoder.GetFrameCount().ok()
    }
}

/// The most a frame is blurred, in its own pixels: a bigger blur reads the frames smaller instead.
const MOST_BLUR: usize = 3;

/// The frames' size and blur for a still picture `size` big blurred `blur` of its pixels: smaller
/// for a big blur (looking the same once drawn), when `relative` (its drawn size doesn't follow its
/// pixels: not tiled, nor at its own size).
fn frame_size(size: (u32, u32), blur: usize, relative: bool) -> ((u32, u32), usize) {
    if !relative || blur <= MOST_BLUR {
        return (size, blur);
    }
    let k = MOST_BLUR as f64 / blur as f64;
    let side = |v: u32| ((f64::from(v) * k).round() as u32).max(1);
    ((side(size.0), side(size.1)), MOST_BLUR)
}

/// Starts playing the GIF at `path` as the wallpaper, each frame made `size` pixels (the still
/// picture's size) and blurred `blur` of those pixels (`wrap`: round its edges, for a tiled one);
/// `relative`: see [`frame_size`]. `hwnd`: the window to paint again when a late frame is ready.
/// Stops what played before.
pub fn start(path: &str, size: (u32, u32), blur: usize, wrap: bool, relative: bool, hwnd: isize) {
    let gen = GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let (size, blur) = frame_size(size, blur, relative);
    *state() = Some(Play { gen, current: None, next: None, due: None, left: 100 });
    ROOM.notify_all();
    let path = path.to_string();
    if !shell::background("wallpaper gif", move || run(gen, &path, size, blur, wrap, hwnd)) {
        stop();
    }
}

/// Stops playing (the wallpaper changed, or went): its thread ends and lets go of its frames.
pub fn stop() {
    GEN.fetch_add(1, Ordering::SeqCst);
    *state() = None;
    ROOM.notify_all();
}

/// Glint came to the front (true) or went behind another app (false): plays or pauses.
pub fn set_playing(on: bool) {
    if PLAYING.swap(on, Ordering::SeqCst) == on {
        return;
    }
    if !on {
        if let Some(p) = state().as_mut() {
            if let Some(due) = p.due.take() {
                p.left = due.saturating_duration_since(Instant::now()).as_millis() as u32;
            }
        }
    }
}

/// The frame to show now (moving on to the next one when the one on screen is done, while
/// playing). None: show the still picture.
pub fn frame() -> Option<Arc<Picture>> {
    let mut s = state();
    let p = s.as_mut()?;
    if PLAYING.load(Ordering::SeqCst) {
        let now = Instant::now();
        let due = *p.due.get_or_insert(now + Duration::from_millis(p.left as u64));
        if now >= due {
            if let Some((pic, ms)) = p.next.take() {
                p.current = Some(pic);
                // Far behind (the window wasn't painted for a while): start this one afresh,
                // rather than racing through the ones missed.
                let from = if now.duration_since(due) > Duration::from_millis(250) { now } else { due };
                p.due = Some(from + Duration::from_millis(ms as u64));
                ROOM.notify_all();
            }
        }
    }
    p.current.clone().filter(|c| !c.is_lost())
}

/// How long until the next frame is due (milliseconds), while a GIF plays; None when nothing
/// plays (or it's paused). window.rs paints again then.
pub fn wake_in() -> Option<u32> {
    if !PLAYING.load(Ordering::SeqCst) {
        return None;
    }
    let s = state();
    let p = s.as_ref()?;
    let Some(due) = p.due else { return Some(p.left.max(10)) };
    if p.next.is_none() {
        // Not read yet: its thread paints the window when it is; this is only in case.
        return Some(100);
    }
    Some((due.saturating_duration_since(Instant::now()).as_millis() as u32).max(10))
}

/// Whether start `gen` is still the one playing.
fn current(gen: u64) -> bool {
    GEN.load(Ordering::SeqCst) == gen
}

/// The GIF's thread: reads frame after frame, looping, one ahead of the one on screen.
fn run(gen: u64, path: &str, size: (u32, u32), blur: usize, wrap: bool, hwnd: isize) {
    let _com = ComGuard::init();
    // The file stays open while it plays, shared every way: it can still be deleted, renamed or
    // written over meanwhile (a broken frame then just ends the loop early).
    let wide = wide_path(path);
    // SAFETY: the name buffer outlives the call.
    let file = unsafe { CreateFileW(PCWSTR(wide.as_ptr()), GENERIC_READ.0, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, None, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, None) }.ok();
    if let Some(file) = file {
        let made = thumbs::wic_factory().and_then(|wic| {
            // SAFETY: an open file handle, kept open until the decoder is gone (below).
            let decoder = unsafe { wic.CreateDecoderFromFileHandle(file.0 as usize, std::ptr::null(), WICDecodeMetadataCacheOnDemand) }.ok()?;
            Some((wic, decoder))
        });
        if let Some((wic, decoder)) = made {
            play(gen, &wic, &decoder, size, blur, wrap, hwnd);
        }
        // SAFETY: our own handle, opened above; the decoder that read from it is gone.
        unsafe {
            let _ = CloseHandle(file);
        }
    }
    // Done (let go of, or the file couldn't be read): the still picture stays.
    let mut s = state();
    if s.as_ref().is_some_and(|p| p.gen == gen) {
        *s = None;
    }
}

fn play(gen: u64, wic: &IWICImagingFactory, decoder: &IWICBitmapDecoder, size: (u32, u32), blur: usize, wrap: bool, hwnd: isize) -> Option<()> {
    // SAFETY: plain queries on an owned decoder.
    let count = unsafe { decoder.GetFrameCount() }.ok()?;
    if count < 2 {
        return None;
    }
    let screen = unsafe { decoder.GetMetadataQueryReader() }.ok();
    // SAFETY: as above.
    let first = unsafe { decoder.GetFrame(0) }.ok()?;
    let (mut fw, mut fh) = (0u32, 0u32);
    unsafe { first.GetSize(&mut fw, &mut fh) }.ok()?;
    let sw = screen.as_ref().and_then(|r| number(r, w!("/logscrdesc/Width"))).filter(|&v| v > 0).unwrap_or(fw);
    let sh = screen.as_ref().and_then(|r| number(r, w!("/logscrdesc/Height"))).filter(|&v| v > 0).unwrap_or(fh);
    if sw == 0 || sh == 0 || u64::from(sw) * u64::from(sh) > MAX_CANVAS {
        return None;
    }
    let mut composer = Composer::new(sw, sh);
    let mut i = 0u32;
    // The first time round, frame 0 is the still picture already on screen.
    let mut first_round = true;
    let mut good = 0u32;
    loop {
        if !current(gen) {
            return Some(());
        }
        if i >= count {
            if good < 2 {
                return None;
            }
            (i, first_round, composer) = (0, false, Composer::new(sw, sh));
        }
        let Some((canvas, delay)) = compose(wic, decoder, &mut composer, i, (sw, sh)) else {
            // A broken frame: the frames before it loop.
            if i < 2 {
                return None;
            }
            i = count;
            continue;
        };
        good = good.max(i + 1);
        if first_round && i == 0 {
            if let Some(p) = state().as_mut().filter(|p| p.gen == gen) {
                p.left = delay;
            }
            i += 1;
            continue;
        }
        let pic = make(wic, canvas, (sw, sh), size, blur, wrap)?;
        // Wait for room (the frame before it went on screen), or for being let go.
        let mut s = state();
        loop {
            match s.as_ref() {
                Some(p) if p.gen == gen && p.next.is_some() => {
                    s = ROOM.wait(s).unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                Some(p) if p.gen == gen => break,
                _ => return Some(()),
            }
        }
        let p = s.as_mut()?;
        p.next = Some((pic, delay));
        // Late (the one on screen is done already): paint now rather than at the window's next try.
        let late = p.due.is_some_and(|d| d <= Instant::now()) && PLAYING.load(Ordering::SeqCst);
        drop(s);
        if late && hwnd != 0 {
            // SAFETY: invalidating a window from another thread is allowed; a stale handle just fails.
            unsafe {
                let _ = InvalidateRect(Some(HWND(hwnd as *mut _)), None, false);
            }
        }
        i += 1;
    }
}

/// Puts frame `i` on the canvas: the whole picture as it shows then, and how long it stays.
fn compose<'a>(wic: &IWICImagingFactory, decoder: &IWICBitmapDecoder, composer: &'a mut Composer, i: u32, (sw, sh): (u32, u32)) -> Option<(&'a [u8], u32)> {
    // SAFETY: owned WIC wrappers; the pixel buffer is exactly the frame's size.
    unsafe {
        let frame = decoder.GetFrame(i).ok()?;
        let meta = frame.GetMetadataQueryReader().ok();
        let get = |name: PCWSTR| meta.as_ref().and_then(|m| number(m, name));
        let (mut w, mut h) = (0u32, 0u32);
        // A frame bigger than the canvas is broken (or made to use up memory).
        if frame.GetSize(&mut w, &mut h).is_err() || w == 0 || h == 0 || w > sw || h > sh {
            return None;
        }
        let patch = Patch { x: get(w!("/imgdesc/Left")).unwrap_or(0), y: get(w!("/imgdesc/Top")).unwrap_or(0), w, h };
        let disposal = disposal_of(get(w!("/grctlext/Disposal")).unwrap_or(0));
        let delay = delay_ms(get(w!("/grctlext/Delay")).unwrap_or(0));
        let conv = wic.CreateFormatConverter().ok()?;
        let source = frame.cast::<IWICBitmapSource>().ok()?;
        conv.Initialize(&source, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom).ok()?;
        let mut px: Vec<u8> = Vec::new();
        px.try_reserve_exact(w as usize * h as usize * 4).ok()?;
        px.resize(w as usize * h as usize * 4, 0);
        conv.CopyPixels(std::ptr::null(), w * 4, &mut px).ok()?;
        Some((composer.next(&px, patch, disposal), delay))
    }
}

/// The canvas as a wallpaper frame: made `size` (Fant, as the still picture), and blurred.
fn make(wic: &IWICImagingFactory, canvas: &[u8], (sw, sh): (u32, u32), size: (u32, u32), blur: usize, wrap: bool) -> Option<Arc<Picture>> {
    let (tw, th) = (size.0.clamp(1, sw), size.1.clamp(1, sh));
    let len = tw as usize * th as usize * 4;
    let mut pixels: Vec<u8> = Vec::new();
    pixels.try_reserve_exact(len).ok()?;
    if (tw, th) == (sw, sh) {
        pixels.extend_from_slice(canvas);
    } else {
        pixels.resize(len, 0);
        // SAFETY: the canvas is sw x sh premultiplied BGRA and outlives the calls; WIC objects are
        // owned wrappers; `pixels` is exactly th rows of tw * 4 bytes.
        unsafe {
            let bmp = wic.CreateBitmapFromMemory(sw, sh, &GUID_WICPixelFormat32bppPBGRA, sw * 4, canvas).ok()?;
            let scaler = wic.CreateBitmapScaler().ok()?;
            scaler.Initialize(&bmp, tw, th, WICBitmapInterpolationModeFant).ok()?;
            scaler.CopyPixels(std::ptr::null(), tw * 4, &mut pixels).ok()?;
        }
    }
    thumbs::blur_pixels(&mut pixels, tw as usize, th as usize, blur, wrap);
    Picture::new(tw, th, pixels, false)
}

/// Reads a whole number from a WIC metadata reader (None when it isn't there).
fn number(reader: &IWICMetadataQueryReader, name: PCWSTR) -> Option<u32> {
    let mut v = PROPVARIANT::default();
    // SAFETY: `v` is a valid PROPVARIANT, cleared after use; the name is a static string.
    unsafe {
        reader.GetMetadataByName(name, &mut v).ok()?;
        let n = PropVariantToUInt32(&v).ok();
        let _ = PropVariantClear(&mut v);
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pic() -> Arc<Picture> {
        Picture::new(1, 1, vec![0; 4], false).unwrap()
    }

    #[test]
    fn frames_move_on_only_while_playing() {
        let gen = GEN.fetch_add(1, Ordering::SeqCst) + 1;
        *state() = Some(Play { gen, current: None, next: Some((pic(), 40)), due: None, left: 30 });
        // Behind another app: no frame moves, and the window isn't woken.
        set_playing(false);
        assert!(frame().is_none());
        assert_eq!(wake_in(), None);
        std::thread::sleep(Duration::from_millis(50));
        assert!(frame().is_none(), "paused: still the first frame");
        // In front: the first frame's 30 ms run from now, then the next one shows.
        set_playing(true);
        assert!(frame().is_none());
        assert!(wake_in().is_some_and(|ms| ms <= 30));
        std::thread::sleep(Duration::from_millis(40));
        let shown = frame().expect("the next frame");
        assert!(state().as_ref().unwrap().next.is_none(), "room for the one after");
        // Paused again: it stays on that frame, with what was left of it kept.
        set_playing(false);
        assert_eq!(frame().map(|p| p.id()), Some(shown.id()));
        assert!(state().as_ref().unwrap().left <= 40);
        stop();
        assert!(frame().is_none());
        assert_eq!(wake_in(), None);
    }
}
