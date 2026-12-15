//! Screen sharing via the xdg-desktop-portal ScreenCast interface + PipeWire.
//!
//! This is the standard way to capture the screen on Wayland (GNOME on
//! Fedora, KDE, ...). The first time, the desktop shows its normal "share your
//! screen" dialog; we ask it to remember the choice so later calls don't ask
//! again.

use std::os::fd::OwnedFd;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use ashpd::desktop::PersistMode;
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType, StartCastOptions};
use image::{RgbImage, imageops::FilterType};
use pipewire as pw;
use pw::{properties::properties, spa};

use std::sync::atomic::{AtomicBool, Ordering};

use crate::config;
use crate::state::{ScreenState, SharedRef};

/// How often the PipeWire callback copies a frame out of the stream.
const COPY_INTERVAL: Duration = Duration::from_millis(300);

#[derive(Clone, Copy, Debug, PartialEq)]
enum PixelLayout {
    Bgrx,
    Rgbx,
    Xrgb,
    Xbgr,
    Rgb,
    Bgr,
}

impl PixelLayout {
    fn from_spa(f: spa::param::video::VideoFormat) -> Option<Self> {
        use spa::param::video::VideoFormat as F;
        Some(match f {
            F::BGRx | F::BGRA => Self::Bgrx,
            F::RGBx | F::RGBA => Self::Rgbx,
            F::xRGB | F::ARGB => Self::Xrgb,
            F::xBGR | F::ABGR => Self::Xbgr,
            F::RGB => Self::Rgb,
            F::BGR => Self::Bgr,
            _ => return None,
        })
    }

    fn bpp(self) -> usize {
        match self {
            Self::Rgb | Self::Bgr => 3,
            _ => 4,
        }
    }

    /// Byte offsets of R, G, B inside one pixel.
    fn rgb_offsets(self) -> [usize; 3] {
        match self {
            Self::Bgrx => [2, 1, 0],
            Self::Rgbx => [0, 1, 2],
            Self::Xrgb => [1, 2, 3],
            Self::Xbgr => [3, 2, 1],
            Self::Rgb => [0, 1, 2],
            Self::Bgr => [2, 1, 0],
        }
    }
}

/// A raw frame copied out of PipeWire.
pub struct RawFrame {
    layout: PixelLayout,
    width: u32,
    height: u32,
    stride: usize,
    data: Vec<u8>,
    pub seq: u64,
}

impl RawFrame {
    /// Convert to RGB, scale so the longest side is at most `max_side`, and
    /// encode as JPEG.
    pub fn to_jpeg(&self, max_side: u32) -> Result<Vec<u8>> {
        let (w, h) = (self.width as usize, self.height as usize);
        let bpp = self.layout.bpp();
        let [ro, go, bo] = self.layout.rgb_offsets();
        let mut rgb = Vec::with_capacity(w * h * 3);
        for y in 0..h {
            let row = &self.data[y * self.stride..y * self.stride + w * bpp];
            for px in row.chunks_exact(bpp) {
                rgb.extend_from_slice(&[px[ro], px[go], px[bo]]);
            }
        }
        let img = RgbImage::from_raw(self.width, self.height, rgb).ok_or_else(|| anyhow!("bad frame size"))?;
        let longest = self.width.max(self.height);
        let img = if longest > max_side {
            let scale = max_side as f32 / longest as f32;
            let nw = ((self.width as f32 * scale).round() as u32).max(1);
            let nh = ((self.height as f32 * scale).round() as u32).max(1);
            image::imageops::resize(&img, nw, nh, FilterType::Triangle)
        } else {
            img
        };
        let mut out = Vec::new();
        let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 75);
        img.write_with_encoder(enc).context("jpeg encode")?;
        Ok(out)
    }
}

pub type LatestFrame = Arc<Mutex<Option<RawFrame>>>;

/// Ask the desktop for screen access and start streaming frames into `sink`.
/// Setting `stop` cancels a pending pop-up or ends the running share.
/// With `use_remembered`, a previously remembered screen is reused without a
/// pop-up; otherwise the pop-up is always shown.
pub async fn start(shared: SharedRef, sink: LatestFrame, stop: Arc<AtomicBool>, use_remembered: bool) -> Result<()> {
    // Our own D-Bus connection, so we know the pop-up's request path and can close it.
    let conn = ashpd::zbus::Connection::session().await.context("connecting to the desktop (D-Bus)")?;
    let proxy = Screencast::with_connection(conn.clone()).await.context("screen-share portal not available")?;

    let cursor = match proxy.available_cursor_modes().await {
        Ok(m) if m.contains(CursorMode::EMBEDDED) => CursorMode::EMBEDDED,
        _ => CursorMode::HIDDEN,
    };
    let token = if use_remembered { config::load_restore_token() } else { None };
    log::info!("asking the desktop for the screen (remembered choice: {})", token.is_some());

    let session = proxy.create_session(Default::default()).await.context("creating screen-share session")?;
    proxy
        .select_sources(
            &session,
            SelectSourcesOptions::default()
                .set_cursor_mode(cursor)
                .set_sources(SourceType::MONITOR)
                .set_multiple(false)
                .set_restore_token(token.as_deref())
                .set_persist_mode(PersistMode::ExplicitlyRevoked),
        )
        .await
        .context("selecting screen")?;

    // Wait for the person to answer the pop-up, unless the share is cancelled
    // (e.g. they pressed "Share my screen" again because the pop-up got lost).
    let start_opts = StartCastOptions::default();
    let request_path = handle_token_of(&start_opts).and_then(|t| request_path(&conn, &t));
    let answer = {
        let started = proxy.start(&session, None, start_opts);
        tokio::pin!(started);
        loop {
            tokio::select! {
                r = &mut started => break Some(r),
                _ = tokio::time::sleep(Duration::from_millis(150)) => {
                    if stop.load(Ordering::Relaxed) || shared.hung_up() {
                        break None;
                    }
                }
            }
        }
    };
    let Some(answer) = answer else {
        // Close the pop-up itself (Request.Close), then the session.
        if let Some(path) = &request_path {
            let r = close_request(&conn, path).await;
            log::info!("screen pop-up cancelled; request close: {r:?}");
        }
        let _ = session.close().await;
        bail!("cancelled");
    };
    let response = match answer.and_then(|r| r.response()) {
        Ok(r) => r,
        Err(e) => {
            // A stale token can make the request fail; forget it for next time.
            config::clear_restore_token();
            return Err(anyhow!("screen sharing was not allowed ({e})"));
        }
    };
    match response.restore_token() {
        Some(t) => config::save_restore_token(t),
        None => config::clear_restore_token(),
    }
    let stream = response
        .streams()
        .first()
        .cloned()
        .ok_or_else(|| anyhow!("no screen was selected"))?;
    let node_id = stream.pipe_wire_node_id();
    log::info!("screen stream node {node_id}, size {:?}", stream.size());

    let fd = proxy
        .open_pipe_wire_remote(&session, Default::default())
        .await
        .context("opening PipeWire remote")?;

    let shared2 = shared.clone();
    let stop2 = stop.clone();
    std::thread::Builder::new().name("screen".into()).spawn(move || {
        let res = run_pipewire(node_id, fd, sink.clone(), shared2.clone(), stop2.clone());
        *sink.lock().unwrap() = None;
        // Only report if this share wasn't replaced/ended on purpose.
        if !stop2.load(Ordering::Relaxed) && !shared2.hung_up() {
            if let Err(e) = res {
                log::error!("screen capture stopped: {e}");
            }
            shared2.set_screen(ScreenState::Off);
        }
    })?;

    // Keep the portal session open until this share is stopped.
    tokio::spawn(async move {
        while !shared.hung_up() && !stop.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        let _ = session.close().await;
        drop(proxy);
    });

    Ok(())
}

/// The random `handle_token` ashpd put in the options; it names the request object.
fn handle_token_of(opts: &StartCastOptions) -> Option<String> {
    use ashpd::wire::{LE, OwnedVariant, serialized::Context, to_bytes};
    let data = to_bytes(Context::new(LE, 0), opts).ok()?;
    let (map, _): (std::collections::HashMap<String, OwnedVariant>, usize) = data.deserialize().ok()?;
    let v = map.get("handle_token")?;
    String::try_from(v.try_clone().ok()?).ok()
}

/// Object path of a portal request, per the xdg-desktop-portal spec.
fn request_path(conn: &ashpd::zbus::Connection, token: &str) -> Option<String> {
    let sender = conn.unique_name()?.trim_start_matches(':').replace('.', "_");
    Some(format!("/org/freedesktop/portal/desktop/request/{sender}/{token}"))
}

/// org.freedesktop.portal.Request.Close: ends the pending pop-up.
async fn close_request(conn: &ashpd::zbus::Connection, path: &str) -> Result<()> {
    conn.call_method(
        Some("org.freedesktop.portal.Desktop"),
        path,
        Some("org.freedesktop.portal.Request"),
        "Close",
        &(),
    )
    .await?;
    Ok(())
}

struct UserData {
    format: spa::param::video::VideoInfoRaw,
    layout: Option<PixelLayout>,
    sink: LatestFrame,
    last_copy: Option<Instant>,
    seq: u64,
}

fn run_pipewire(node_id: u32, fd: OwnedFd, sink: LatestFrame, shared: SharedRef, stop: Arc<AtomicBool>) -> Result<()> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextBox::new(mainloop.loop_(), None)?;
    let core = context.connect_fd(fd, None)?;

    let stream = pw::stream::StreamBox::new(
        &core,
        "penq-ai-screen",
        properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )?;

    let data = UserData {
        format: Default::default(),
        layout: None,
        sink,
        last_copy: None,
        seq: 0,
    };

    let shared_state = shared.clone();
    let stop_state = stop.clone();
    let _listener = stream
        .add_local_listener_with_user_data(data)
        .state_changed(move |_, ud, old, new| {
            log::info!("screen stream: {old:?} -> {new:?}");
            if stop_state.load(Ordering::Relaxed) {
                return;
            }
            match new {
                pw::stream::StreamState::Streaming => shared_state.set_screen(ScreenState::On),
                // Stopped from the desktop (e.g. "Stop sharing" in the top bar) or failed.
                pw::stream::StreamState::Error(_) | pw::stream::StreamState::Unconnected => {
                    *ud.sink.lock().unwrap() = None;
                    shared_state.set_screen(ScreenState::Off);
                }
                _ => {}
            }
        })
        .param_changed(|_, ud, id, param| {
            let Some(param) = param else { return };
            if id != pw::spa::param::ParamType::Format.as_raw() {
                return;
            }
            let Ok((mt, mst)) = pw::spa::param::format_utils::parse_format(param) else {
                return;
            };
            if mt != pw::spa::param::format::MediaType::Video || mst != pw::spa::param::format::MediaSubtype::Raw {
                return;
            }
            if ud.format.parse(param).is_err() {
                log::warn!("could not parse screen video format");
                return;
            }
            ud.layout = PixelLayout::from_spa(ud.format.format());
            log::info!(
                "screen format {:?} {}x{} -> {:?}",
                ud.format.format(),
                ud.format.size().width,
                ud.format.size().height,
                ud.layout
            );
        })
        .process(|stream, ud| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let Some(layout) = ud.layout else { return };
            if ud.last_copy.is_some_and(|t| t.elapsed() < COPY_INTERVAL) {
                return;
            }
            let datas = buffer.datas_mut();
            let Some(d) = datas.first_mut() else { return };
            let (offset, size, stride) = {
                let c = d.chunk();
                (c.offset() as usize, c.size() as usize, c.stride())
            };
            if size == 0 {
                // Cursor-only update; no new picture.
                return;
            }
            let w = ud.format.size().width;
            let h = ud.format.size().height;
            let stride = if stride > 0 { stride as usize } else { w as usize * layout.bpp() };
            if w == 0 || h == 0 {
                return;
            }
            let Some(bytes) = d.data() else { return };
            let need = stride * (h as usize - 1) + w as usize * layout.bpp();
            if offset + need > bytes.len() {
                return;
            }
            ud.seq += 1;
            let frame = RawFrame {
                layout,
                width: w,
                height: h,
                stride,
                data: bytes[offset..offset + need].to_vec(),
                seq: ud.seq,
            };
            *ud.sink.lock().unwrap() = Some(frame);
            ud.last_copy = Some(Instant::now());
        })
        .register()?;

    use pw::spa::param::video::VideoFormat as VF;
    let obj = pw::spa::pod::object!(
        pw::spa::utils::SpaTypes::ObjectParamFormat,
        pw::spa::param::ParamType::EnumFormat,
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::MediaType,
            Id,
            pw::spa::param::format::MediaType::Video
        ),
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::MediaSubtype,
            Id,
            pw::spa::param::format::MediaSubtype::Raw
        ),
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VF::BGRx,
            VF::BGRx,
            VF::BGRA,
            VF::RGBx,
            VF::RGBA,
            VF::xRGB,
            VF::ARGB,
            VF::xBGR,
            VF::ABGR,
            VF::RGB,
            VF::BGR,
        ),
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            pw::spa::utils::Rectangle { width: 1920, height: 1080 },
            pw::spa::utils::Rectangle { width: 1, height: 1 },
            pw::spa::utils::Rectangle { width: 8192, height: 8192 }
        ),
        pw::spa::pod::property!(
            pw::spa::param::format::FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            pw::spa::utils::Fraction { num: 5, denom: 1 },
            pw::spa::utils::Fraction { num: 0, denom: 1 },
            pw::spa::utils::Fraction { num: 60, denom: 1 }
        ),
    );
    let values: Vec<u8> = pw::spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &pw::spa::pod::Value::Object(obj),
    )
    .map_err(|e| anyhow!("pod serialize: {e:?}"))?
    .0
    .into_inner();
    let mut params = [spa::pod::Pod::from_bytes(&values).ok_or_else(|| anyhow!("bad pod"))?];

    stream.connect(
        spa::utils::Direction::Input,
        Some(node_id),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;

    // Stop the loop when the call ends.
    let ml = mainloop.downgrade();
    let timer = mainloop.loop_().add_timer(move |_| {
        if (shared.hung_up() || stop.load(Ordering::Relaxed))
            && let Some(ml) = ml.upgrade() { ml.quit(); }
    });
    timer
        .update_timer(Some(Duration::from_millis(300)), Some(Duration::from_millis(300)))
        .into_result()?;

    mainloop.run();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_request_token() {
        let t = handle_token_of(&StartCastOptions::default()).expect("token");
        assert!(!t.is_empty());
    }
}
