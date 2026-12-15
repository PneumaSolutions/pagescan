//! Document cameras on Windows, through DirectShow: each scan is one picture, taken once the camera's picture has settled.
//!
//! A camera takes seconds to get ready each time it starts, so it is kept running on a thread of its own between scans, until [`IDLE`] passes without one or [`crate::close_cameras`] is called.
mod graph;

use std::{
    hash::{DefaultHasher, Hash, Hasher},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use image::DynamicImage;

use crate::{
    ColorMode, Device, ErrorKind, Progress, ScanError, ScanOptions, ScanOutcome, Source,
    SourceChoice, SourceKind,
    common::{
        CANCELLED_MESSAGE,
        delivery::{OnPage, Pages},
        settle::{Look, Settle},
    },
};

use super::{Apartment, adopt_scan, debug};
use graph::{Camera, Stream};

/// Starts every camera's device ID, so a scan can tell a camera from a scanner.
const PREFIX: &str = "camera:";
/// The one source a camera has.
const SOURCE: &str = "camera";
/// How long a camera is kept running after a scan, ready for the next page.
const IDLE: Duration = Duration::from_secs(60);
/// How long a scan waits for the picture to settle. The PEARL took about five seconds from the start.
const SETTLE_LIMIT: Duration = Duration::from_secs(30);
/// How often the picture is looked at while it settles.
const LOOK_EVERY: Duration = Duration::from_millis(300);
/// Past the settle limit, how long the caller waits for the camera's thread before giving up on it.
const GIVE_UP_AFTER: Duration = Duration::from_secs(30);
const LIST_LIMIT: Duration = Duration::from_secs(15);

/// Freedom Scientific's own driver for the PEARL, which only its own software may use; its bridge, "PEARL Proxy", is the one for everyone else.
const PRIVATE: &[&str] = &["PEARL"];

pub(crate) fn is_camera(device: &str) -> bool {
    device.starts_with(PREFIX)
}

fn id(camera: &Camera) -> String {
    if camera.path.is_empty() {
        // A camera that is only software has no device path.
        format!("{PREFIX}{}|{}", camera.class, camera.name)
    } else {
        format!("{PREFIX}{}", camera.path)
    }
}

pub(crate) fn devices() -> Result<Vec<Device>, ScanError> {
    let (sender, receiver) = mpsc::channel();
    // On a thread of its own, in its own COM apartment, whatever the caller's thread is.
    thread::Builder::new()
        .name("pagescan-cameras".into())
        .spawn(move || {
            let listed = Apartment::enter().and_then(|_apartment| {
                Ok(graph::cameras()?
                    .iter()
                    .filter(|camera| {
                        let private = PRIVATE.contains(&camera.name.as_str());
                        if private {
                            debug(&format!(
                                "left out {}, which only its maker's software may use",
                                camera.name
                            ));
                        }
                        !private
                    })
                    .map(|camera| {
                        Device::new(
                            id(camera),
                            camera.name.clone(),
                            vec![Source::new(SOURCE, SourceKind::Camera, false)],
                        )
                    })
                    .collect::<Vec<_>>())
            });
            let _ = sender.send(listed);
        })
        .map_err(|e| ScanError::new(format!("Could not look for cameras: {e}")))?;
    match receiver.recv_timeout(LIST_LIMIT) {
        Ok(Ok(devices)) => Ok(devices),
        Ok(Err(e)) => Err(ScanError::new(format!(
            "Could not look for cameras: {}",
            describe(&e)
        ))),
        Err(_) => Err(ScanError::new(
            "Looking for cameras took too long. A camera driver may not be answering.",
        )),
    }
}

/// A Windows error in words. DirectShow's own codes get Windows' general messages, which are about something else entirely, so those are given as numbers.
fn describe(error: &windows::core::Error) -> String {
    let code = error.code().0 as u32;
    // FACILITY_ITF, where DirectShow's codes are.
    if code >> 16 & 0x1fff == 4 {
        format!("error {code:#010x}")
    } else {
        format!("{} ({code:#010x})", error.message().trim())
    }
}

enum Request {
    Picture {
        device: String,
        color: ColorMode,
        stop: Arc<AtomicBool>,
        reply: mpsc::Sender<Result<DynamicImage, ScanError>>,
    },
    Close,
}

/// The thread that keeps the camera running, while there is one.
static WORKER: Mutex<Option<mpsc::Sender<Request>>> = Mutex::new(None);

pub(crate) fn close() {
    if let Some(worker) = WORKER.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = worker.send(Request::Close);
    }
}

/// Sends the request to the camera's thread, starting one if there is none.
fn ask(request: Request) -> Result<(), ScanError> {
    let mut worker = WORKER.lock().unwrap_or_else(|e| e.into_inner());
    let request = match worker.as_ref() {
        Some(running) => match running.send(request) {
            Ok(()) => return Ok(()),
            // The thread ended after going idle.
            Err(mpsc::SendError(request)) => request,
        },
        None => request,
    };
    let (sender, requests) = mpsc::channel();
    thread::Builder::new()
        .name("pagescan-camera".into())
        .spawn(move || serve(&requests))
        .map_err(|e| ScanError::new(format!("Could not start the camera's thread: {e}")))?;
    let _ = sender.send(request);
    *worker = Some(sender);
    Ok(())
}

fn serve(requests: &mpsc::Receiver<Request>) {
    let apartment = Apartment::enter();
    let mut running: Option<(String, Stream)> = None;
    while let Ok(Request::Picture {
        device,
        color,
        stop,
        reply,
    }) = requests.recv_timeout(IDLE)
    {
        let picture = match &apartment {
            Ok(_) => take(&mut running, &device, color, &stop),
            Err(e) => Err(ScanError::new(format!(
                "The camera could not be started: {}",
                describe(e)
            ))),
        };
        let _ = reply.send(picture);
    }
    // Idle, closed, or given up on: the camera goes with its graph.
    drop(running);
    debug("camera closed");
}

/// Starts the camera if it isn't running already, and takes one settled picture with it. A camera that fails is stopped, so the next scan starts it afresh.
fn take(
    running: &mut Option<(String, Stream)>,
    device: &str,
    color: ColorMode,
    stop: &AtomicBool,
) -> Result<DynamicImage, ScanError> {
    if running.as_ref().is_none_or(|(id, _)| id != device) {
        *running = None;
        *running = Some((device.to_string(), start(device)?));
    }
    let Some((_, stream)) = running.as_ref() else {
        unreachable!("started just above");
    };
    let picture = settled(stream, stop, SETTLE_LIMIT);
    if picture
        .as_ref()
        .is_err_and(|e| e.kind != ErrorKind::Cancelled)
    {
        *running = None;
    }
    Ok(match (picture?, color) {
        (image, ColorMode::Gray) => DynamicImage::ImageLuma8(image.to_luma8()),
        (image, _) => DynamicImage::ImageRgb8(image.to_rgb8()),
    })
}

fn start(device: &str) -> Result<Stream, ScanError> {
    let cameras = graph::cameras()
        .map_err(|e| ScanError::new(format!("Could not look for cameras: {}", describe(&e))))?;
    let camera = cameras
        .iter()
        .find(|camera| id(camera) == device)
        .ok_or_else(|| {
            ScanError::new("The camera was not found. Check that it is plugged in, then look for scanners again.")
                .with_kind(ErrorKind::NotFound)
        })?;
    Stream::start(camera).map_err(|e| {
        // E_FAIL carries a reason of pagescan's own, such as a camera with no picture sizes.
        if e.code().0 as u32 == 0x8000_4005 {
            ScanError::new(format!("The camera could not be started: {}", e.message()))
        } else {
            ScanError::new(format!(
                "The camera could not be started. Another program may be using it: close that program and try again. ({})",
                describe(&e)
            ))
        }
    })
}

/// Waits for the camera's picture to be lit and to stop changing, and gives it. A picture that is live but still changing when time runs out is given anyway: a hand or a page still moving shouldn't lose the page.
fn settled(stream: &Stream, stop: &AtomicBool, limit: Duration) -> Result<DynamicImage, ScanError> {
    let started = Instant::now();
    let mut settle = Settle::default();
    loop {
        if stop.load(Ordering::Acquire) {
            return Err(ScanError::new(CANCELLED_MESSAGE).with_kind(ErrorKind::Cancelled));
        }
        if let Some(problem) = stream.problem() {
            return Err(ScanError::new(problem));
        }
        let asked = Instant::now();
        let frame = stream.frame().map_err(|e| {
            ScanError::new(format!(
                "Could not read the camera's picture: {}",
                describe(&e)
            ))
        })?;
        if let Some(frame) = frame {
            let image = stream.decode(&frame).map_err(ScanError::new)?;
            let look = Look::of(&image.to_luma8());
            let mut hasher = DefaultHasher::new();
            frame.hash(&mut hasher);
            let ready = settle.add(look, hasher.finish());
            debug(&format!(
                "{:.1} s: brightness {:.1}, sharpness {:.2}, {} frames",
                started.elapsed().as_secs_f32(),
                look.brightness,
                look.sharpness,
                stream.frames()
            ));
            if ready || (settle.live() && started.elapsed() >= limit) {
                return Ok(image);
            }
        }
        if started.elapsed() >= limit {
            return Err(ScanError::new(format!(
                "The camera didn't send a picture within {} seconds. Check that its light is on and its lens is open, then try again.",
                limit.as_secs()
            )));
        }
        thread::sleep(LOOK_EVERY.saturating_sub(asked.elapsed()));
    }
}

/// One picture from the camera in `options.device`, as a one-page scan.
pub(crate) fn scan(
    options: &ScanOptions,
    stop: Arc<AtomicBool>,
    mut progress: impl FnMut(Progress),
    on_page: Option<OnPage<'_>>,
) -> ScanOutcome {
    let failed = |error: ScanError| ScanOutcome {
        error: Some(error),
        ..ScanOutcome::default()
    };
    adopt_scan(&stop);
    if options.duplex
        || !matches!(&options.source, SourceChoice::Auto)
            && options.source != SourceChoice::Id(SOURCE.into())
    {
        return failed(ScanError::new(
            "A camera has no flatbed or document feeder: scan from its own source.",
        ));
    }
    let (reply, picture) = mpsc::channel();
    let request = Request::Picture {
        device: options.device.clone(),
        color: options.color,
        stop: Arc::clone(&stop),
        reply,
    };
    if let Err(error) = ask(request) {
        return failed(error);
    }
    let deadline = Instant::now() + SETTLE_LIMIT + GIVE_UP_AFTER;
    let picture = loop {
        match picture.recv_timeout(Duration::from_millis(250)) {
            Ok(picture) => break picture,
            Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
            _ => {
                // The camera's driver isn't returning; the next scan gets a thread of its own.
                WORKER.lock().unwrap_or_else(|e| e.into_inner()).take();
                break Err(ScanError::new(
                    "The camera stopped responding. Unplug it and plug it in again, then try again.",
                ));
            }
        }
    };
    let image = match picture {
        Ok(image) => image,
        Err(error) => return failed(error),
    };
    let mut pages = Pages::new(on_page);
    if let Err(message) = pages.accept(image, |number| progress(Progress::PageDone(number))) {
        return failed(ScanError::new(message));
    }
    ScanOutcome {
        delivered: pages.delivered(),
        pages: pages.into_kept(),
        error: None,
    }
}

#[cfg(test)]
mod tests {
    use std::{env, fs};

    use super::*;

    /// Run with PAGESCAN_CAMERA_VIDEOS set to a folder of AVI files, each black for its first seconds and then the top half red and the bottom half blue, as `ffmpeg -f lavfi -i "color=red:s=640x240:d=20[a];color=blue:s=640x240:d=20[b];[a][b]vstack,fade=t=in:st=3:d=1,noise=alls=4:allf=t" -c:v mjpeg warmup.avi` makes, in any pixel format. Windows' AVI splitter stands in for the camera: everything after the camera's own filter is the same.
    #[test]
    fn a_picture_is_taken_once_the_camera_has_settled() {
        let Some(folder) = env::var_os("PAGESCAN_CAMERA_VIDEOS") else {
            return;
        };
        let _apartment = Apartment::enter().unwrap();
        let mut tested = 0;
        for entry in fs::read_dir(folder).unwrap() {
            let camera = Camera::video(entry.unwrap().path());
            let stream = Stream::start(&camera).unwrap();
            let started = Instant::now();
            let image = settled(&stream, &AtomicBool::new(false), SETTLE_LIMIT).unwrap();
            assert!(
                started.elapsed() > Duration::from_secs(3),
                "{}: taken while dark",
                camera.name
            );
            let image = image.to_rgb8();
            let (right, bottom) = (image.width() - 1, image.height() - 1);
            let (top, bottom) = (
                image.get_pixel(right, 0).0,
                image.get_pixel(right, bottom).0,
            );
            assert!(top[0] > 200 && top[2] < 60, "{}: top {top:?}", camera.name);
            assert!(
                bottom[2] > 200 && bottom[0] < 60,
                "{}: bottom {bottom:?}",
                camera.name
            );
            tested += 1;
        }
        assert!(tested > 0);
    }

    #[test]
    fn a_stop_ends_the_wait() {
        let Some(folder) = env::var_os("PAGESCAN_CAMERA_VIDEOS") else {
            return;
        };
        let _apartment = Apartment::enter().unwrap();
        let path = fs::read_dir(folder)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let stream = Stream::start(&Camera::video(path)).unwrap();
        let stopped = settled(&stream, &AtomicBool::new(true), SETTLE_LIMIT);
        assert_eq!(stopped.unwrap_err().kind, ErrorKind::Cancelled);
    }

    #[test]
    fn cameras_and_scanners_have_ids_apart() {
        assert!(is_camera("camera:\\\\?\\usb#vid_0f4e&pid_030d"));
        assert!(!is_camera("{6BDD1FC6-810F-11D0-BEC7-08002BE2092F}\\0000"));
    }
}
