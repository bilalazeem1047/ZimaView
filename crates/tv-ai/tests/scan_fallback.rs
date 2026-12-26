//! A helper that can't work: the scan runs in this process. `TV_AI_ORT` and
//! `TV_AI_MODELS` (a copy: the log goes beside it).
//! cargo test -p tv-ai --test scan_fallback -- --ignored --nocapture

use std::path::PathBuf;

#[test]
#[ignore]
fn runs_here_when_the_helper_exits_at_once() {
    let models = PathBuf::from(std::env::var_os("TV_AI_MODELS").expect("TV_AI_MODELS"));
    // exits at once on an argument it doesn't know
    let exe = PathBuf::from(std::env::var_os("SystemRoot").expect("SystemRoot")).join("System32/whoami.exe");
    std::env::set_var("TV_AI_SERVER", exe);
    let grey = image::RgbImage::from_pixel(640, 640, image::Rgb([128, 128, 128]));
    let t = std::time::Instant::now();
    let mut clip = tv_ai::clip::ClipImage::load(&models).unwrap();
    assert_eq!(clip.embed(&[grey.clone(), grey.clone()]).unwrap().len(), 2);
    let mut det = tv_ai::faces::Detector::load(&models).unwrap();
    det.detect(&grey).unwrap();
    assert!(tv_ai::test_helper_pid().is_none());
    println!("in-process: gpu clip {} det {}, {:?} in all", clip.gpu, det.gpu, t.elapsed());
    let log = std::fs::read_to_string(models.parent().unwrap().join("scan-gpu.log")).unwrap();
    let tail: Vec<&str> = log.lines().rev().take(2).collect();
    println!("{tail:?}");
    assert!(tail.iter().all(|l| l.ends_with("on the screen's GPU")));
}
