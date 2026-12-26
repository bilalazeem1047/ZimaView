//! The scan helper with the real models, killed mid-scan. `TV_AI_ORT` and
//! `TV_AI_MODELS` (a copy: the log goes beside it).
//! cargo build --release -p tv-ai --examples
//! cargo test --release -p tv-ai --test scan_helper -- --ignored --nocapture

use image::{Rgb, RgbImage};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tv_ai::clip::ClipImage;
use tv_ai::faces::{Detector, Embedder, Face};

const N: u32 = 60;

/// A different picture for each `k`: a drawn face (so the detector has
/// something to find) on a patterned ground.
fn picture(k: u32) -> RgbImage {
    let (cx, cy, r) = ((200 + (k * 37) % 240) as f32, (210 + (k * 53) % 220) as f32, (90 + (k * 7) % 90) as f32);
    let drawn = RgbImage::from_fn(640, 640, |x, y| {
        let (u, v) = ((x as f32 - cx) / r, (y as f32 - cy) / r);
        let oval = |du: f32, dv: f32, a: f32, b: f32| ((u - du) / a).powi(2) + ((v - dv) / b).powi(2) < 1.0;
        if oval(-0.32, -0.2, 0.09, 0.07) || oval(0.32, -0.2, 0.09, 0.07) {
            Rgb([40, 30, 25])
        } else if oval(-0.32, -0.2, 0.18, 0.11) || oval(0.32, -0.2, 0.18, 0.11) {
            Rgb([240, 240, 240])
        } else if oval(-0.32, -0.38, 0.22, 0.05) || oval(0.32, -0.38, 0.22, 0.05) {
            Rgb([70, 45, 30])
        } else if oval(0.0, 0.5, 0.33, 0.1) {
            Rgb([160, 60, 70])
        } else if oval(0.0, 0.18, 0.12, 0.1) {
            Rgb([(190 - k) as u8, 125, 100])
        } else if oval(0.0, 0.0, 0.8, 1.05) {
            Rgb([(235 - k) as u8, (185 - k) as u8, (150 - k) as u8])
        } else if oval(0.0, -0.3, 0.95, 1.1) {
            Rgb([(k * 3) as u8, 40, 20])
        } else {
            Rgb([((x * (k % 7 + 1)) / 8 % 256) as u8, ((y * (k % 5 + 1)) / 8 % 256) as u8, (k * 4) as u8])
        }
    });
    // soft edges look more like a photo to the detector
    image::imageops::blur(&drawn, 3.0)
}

/// A face box in the middle, so every picture has one to fingerprint.
fn middle() -> Face {
    Face { bbox: [200.0, 200.0, 440.0, 440.0], score: 1.0, kps: [[270.0, 280.0], [370.0, 280.0], [320.0, 340.0], [280.0, 390.0], [360.0, 390.0]] }
}

struct Models {
    clip: ClipImage,
    det: Detector,
    rec: Embedder,
}

#[derive(Default)]
struct Results {
    clip: Vec<Vec<f32>>,
    faces: Vec<Vec<Face>>,
    rec: Vec<Vec<f32>>,
}

/// Everything, in turns of 12 pictures. `done` counts model runs.
fn scan(m: &mut Models, imgs: &[RgbImage], done: &AtomicUsize) -> Results {
    let mut r = Results::default();
    for chunk in imgs.chunks(12) {
        r.clip.extend(m.clip.embed(chunk).unwrap());
        done.fetch_add(1, Ordering::SeqCst);
        for i in chunk {
            r.faces.push(m.det.detect(i).unwrap());
            done.fetch_add(1, Ordering::SeqCst);
            r.rec.extend(m.rec.embed(i, &[middle()]).unwrap());
            done.fetch_add(1, Ordering::SeqCst);
        }
    }
    r
}

fn worst(a: &[Vec<f32>], b: &[Vec<f32>]) -> f32 {
    assert_eq!(a.len(), b.len());
    a.iter().zip(b).map(|(a, b)| tv_ai::vec::dot(a, b)).fold(1.0, f32::min)
}

#[test]
#[ignore]
fn survives_its_helper_being_killed() {
    let models = PathBuf::from(std::env::var_os("TV_AI_MODELS").expect("TV_AI_MODELS"));
    // cargo builds the example beside the tests
    let exe = std::env::current_exe().unwrap();
    let server = exe.ancestors().map(|d| d.join("examples/scan_server.exe")).find(|p| p.is_file()).expect("build the scan_server example");
    let log = models.parent().unwrap().join("scan-gpu.log");
    let from = std::fs::read_to_string(&log).map_or(0, |s| s.len());
    let imgs: Vec<RgbImage> = (0..N).map(picture).collect();

    std::env::set_var("TV_AI_SERVER", &server);
    let t = Instant::now();
    let mut m = Models { clip: ClipImage::load(&models).unwrap(), det: Detector::load(&models).unwrap(), rec: Embedder::load(&models).unwrap() };
    println!("loaded in the helper in {:?}; gpu {} {} {}", t.elapsed(), m.clip.gpu, m.det.gpu, m.rec.gpu);
    let t = Instant::now();
    let calm = scan(&mut m, &imgs, &AtomicUsize::new(0));
    println!("undisturbed: {:?}", t.elapsed());

    let (done, over) = (AtomicUsize::new(0), AtomicBool::new(false));
    let t = Instant::now();
    let (rough, kills) = std::thread::scope(|s| {
        let killer = s.spawn(|| {
            // during a CLIP batch, a face finding stretch and a later one
            let mut kills = Vec::new();
            let mut last = 0;
            for at in [25, 62, 100] {
                loop {
                    if over.load(Ordering::SeqCst) {
                        return kills;
                    }
                    let n = done.load(Ordering::SeqCst);
                    if n >= at && tv_ai::test_helper_pid().is_some_and(|p| p != last) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                if let Some(pid) = tv_ai::test_kill_helper() {
                    println!("killed helper {pid} after {} runs", done.load(Ordering::SeqCst));
                    last = pid;
                    kills.push(pid);
                }
            }
            kills
        });
        let r = scan(&mut m, &imgs, &done);
        over.store(true, Ordering::SeqCst);
        (r, killer.join().unwrap())
    });
    println!("with {} kills: {:?}", kills.len(), t.elapsed());
    assert_eq!(kills.len(), 3);
    assert!(tv_ai::test_helper_pid().is_some_and(|p| !kills.contains(&p)));

    assert_eq!((rough.clip.len(), rough.rec.len(), rough.faces.len()), (N as usize, N as usize, N as usize));
    let (c, r) = (worst(&calm.clip, &rough.clip), worst(&calm.rec, &rough.rec));
    println!("worst cosine to the undisturbed run: clip {c}, face {r}");
    assert!(c > 0.999 && r > 0.999);
    // the pictures differ, so matching means they are in order
    let apart = calm.clip.windows(2).map(|w| tv_ai::vec::dot(&w[0], &w[1])).fold(-1.0, f32::max);
    println!("most alike neighbours: clip {apart}");
    assert!(apart < 0.999);
    for (a, b) in calm.faces.iter().zip(&rough.faces) {
        assert_eq!(a.len(), b.len());
        assert!(a.iter().zip(b).all(|(a, b)| a.bbox.iter().zip(&b.bbox).all(|(x, y)| (x - y).abs() < 1.0)));
    }
    let found = calm.faces.iter().map(Vec::len).sum::<usize>();
    println!("faces found: {found}");
    assert!(found > 0);

    // the last session gone, the helper leaves by itself
    let pid = tv_ai::test_helper_pid().unwrap();
    drop(m);
    std::thread::sleep(Duration::from_secs(3));
    let list = std::process::Command::new("tasklist").args(["/FI", &format!("PID eq {pid}"), "/NH"]).output().unwrap();
    assert!(!String::from_utf8_lossy(&list.stdout).contains("scan_server"), "the helper stayed");
    let mut m = Models { clip: ClipImage::load(&models).unwrap(), det: Detector::load(&models).unwrap(), rec: Embedder::load(&models).unwrap() };

    // killed every time it comes back: the scan goes on in this process
    let over = AtomicBool::new(false);
    let t = Instant::now();
    let (kills, v) = std::thread::scope(|s| {
        let killer = s.spawn(|| {
            let mut kills = 0;
            while !over.load(Ordering::SeqCst) {
                kills += tv_ai::test_kill_helper().is_some() as u32;
                std::thread::sleep(Duration::from_millis(1));
            }
            kills
        });
        let v = m.clip.embed(&imgs[..12]).unwrap();
        over.store(true, Ordering::SeqCst);
        (killer.join().unwrap(), v)
    });
    let c = worst(&calm.clip[..12], &v);
    println!("given up after {kills} kills in {:?}, worst cosine {c}", t.elapsed());
    assert!(kills == 5 && c > 0.999);
    assert!(tv_ai::test_helper_pid().is_none());
    println!("--- scan-gpu.log\n{}", &std::fs::read_to_string(&log).unwrap()[from..]);
}
