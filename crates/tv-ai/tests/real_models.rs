//! With the real models: `TV_AI_ORT` (the ONNX Runtime library),
//! `TV_AI_MODELS` (the models folder) and `TV_AI_FACES` (a group photo).
//! cargo test -p tv-ai -- --ignored

use std::path::PathBuf;

fn env(k: &str) -> Option<PathBuf> {
    std::env::var_os(k).map(PathBuf::from)
}

#[test]
#[ignore]
fn finds_and_tells_faces_apart() {
    let (Some(models), Some(photo)) = (env("TV_AI_MODELS"), env("TV_AI_FACES")) else { return };
    let img = image::open(&photo).unwrap().to_rgb8();
    let mut det = tv_ai::faces::Detector::load(&models).unwrap();
    let faces = det.detect(&img).unwrap();
    println!("{} faces: {:?}", faces.len(), faces.iter().map(|f| (f.bbox.map(|v| v.round()), (f.score * 100.0).round())).collect::<Vec<_>>());
    assert!(faces.len() >= 3);
    let mut rec = tv_ai::faces::Embedder::load(&models).unwrap();
    let v = rec.embed(&img, &faces).unwrap();
    // the same photo mirrored: each face should match itself, not the others
    let flip = image::imageops::flip_horizontal(&img);
    let w = img.width() as f32;
    let mirrored: Vec<tv_ai::faces::Face> = faces
        .iter()
        .map(|f| {
            let mut m = f.clone();
            m.bbox = [w - f.bbox[2], f.bbox[1], w - f.bbox[0], f.bbox[3]];
            // left and right landmarks swap sides
            let k = f.kps.map(|p| [w - p[0], p[1]]);
            m.kps = [k[1], k[0], k[2], k[4], k[3]];
            m
        })
        .collect();
    let vm = rec.embed(&flip, &mirrored).unwrap();
    for i in 0..faces.len() {
        let same = tv_ai::vec::dot(&v[i], &vm[i]);
        let other = (0..faces.len()).filter(|&j| j != i).map(|j| tv_ai::vec::dot(&v[i], &vm[j])).fold(f32::MIN, f32::max);
        println!("face {i}: same {same:.2}, best other {other:.2}");
        assert!(same > 0.6 && same > other + 0.3);
    }
}
