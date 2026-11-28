//! Face recognition: find faces, line each one up, turn it into a 512-number
//! "fingerprint", and compare fingerprints (cosine similarity, 1 = identical).
//!
//! Models: InsightFace buffalo_l, run on the CPU with ONNX Runtime so the
//! graphics card stays free for the shared engine's model.
//!   det_10g.onnx   SCRFD-10G face finder (boxes + 5 landmarks)
//!   w600k_r50.onnx ArcFace R50 (WebFace600K) recognizer, 112x112 input
//! Folder: BOW_FACE_MODELS. Personal use: these weights are licensed for
//! non-commercial research.

use anyhow::{anyhow, Context, Result};
use image::{DynamicImage, Rgb, RgbImage};
use ort::session::Session;
use ort::value::Tensor;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const DET_SIZE: u32 = 640;
const DET_SCORE: f32 = 0.5;
const NMS_IOU: f32 = 0.4;
/// Faces narrower than this (pixels, in the original picture) are too small to
/// recognise reliably and are ignored.
pub const MIN_FACE_PX: f32 = 40.0;

/// Where ArcFace expects the eyes, nose and mouth corners in its 112x112 input.
const ARCFACE_DST: [[f32; 2]; 5] = [
    [38.2946, 51.6963], [73.5318, 51.5014], [56.0252, 71.7366], [41.5493, 92.3655], [70.7299, 92.2041],
];

pub struct Face {
    /// x1, y1, x2, y2 in the original picture.
    pub bbox: [f32; 4],
    pub score: f32,
    pub kps: [[f32; 2]; 5],
    /// Unit-length fingerprint.
    pub embedding: Vec<f32>,
}

impl Face {
    pub fn width(&self) -> f32 { self.bbox[2] - self.bbox[0] }
}

struct Models {
    det: Session,
    rec: Session,
    /// Keeps ONNX Runtime alive as long as the sessions.
    _env: ort::environment::Environment,
}

static MODELS: OnceLock<Mutex<Models>> = OnceLock::new();

fn models_dir() -> Result<PathBuf> {
    let dir = std::env::var("BOW_FACE_MODELS").ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
        .context("BOW_FACE_MODELS not set. Add the buffalo_l folder to desktop\\.env")?;
    Ok(PathBuf::from(dir))
}

fn load(dir: &Path) -> Result<Models> {
    let env = ort::init().with_name("bow-faces").build().map_err(|e| anyhow!("ONNX Runtime: {e}"))?;
    let open = |name: &str| -> Result<Session> {
        let p = dir.join(name);
        if !p.is_file() {
            return Err(anyhow!("face model missing: {}", p.display()));
        }
        Session::builder(&env)
            .map_err(|e| anyhow!("{e}"))?
            .with_intra_threads(4)
            .map_err(|e| anyhow!("{e}"))?
            .commit_from_file(&p)
            .map_err(|e| anyhow!("loading {}: {e}", p.display()))
    };
    let (det, rec) = (open("det_10g.onnx")?, open("w600k_r50.onnx")?);
    Ok(Models { det, rec, _env: env })
}

fn models() -> Result<&'static Mutex<Models>> {
    if let Some(m) = MODELS.get() {
        return Ok(m);
    }
    let m = load(&models_dir()?)?;
    Ok(MODELS.get_or_init(|| Mutex::new(m)))
}

/// All faces in a picture (largest first), each with its fingerprint.
pub fn analyze(img: &DynamicImage) -> Result<Vec<Face>> {
    let rgb = img.to_rgb8();
    let lock = models()?;
    let mut m = lock.lock().map_err(|_| anyhow!("face models poisoned"))?;
    let mut faces = detect(&mut m.det, &rgb)?;
    faces.retain(|f| f.width() >= MIN_FACE_PX);
    for f in faces.iter_mut() {
        let crop = align(&rgb, &f.kps);
        f.embedding = embed(&mut m.rec, &crop)?;
    }
    faces.sort_by(|a, b| b.width().total_cmp(&a.width()));
    Ok(faces)
}

pub fn analyze_file(path: &Path) -> Result<Vec<Face>> {
    let img = image::open(path).with_context(|| format!("reading {}", path.display()))?;
    analyze(&img)
}

pub fn similarity(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn normalize(v: &mut [f32]) {
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if n > 0.0 {
        v.iter_mut().for_each(|x| *x /= n);
    }
}

// ── detection (SCRFD) ─────────────────────────────────────────────────────────

fn detect(det: &mut Session, rgb: &RgbImage) -> Result<Vec<Face>> {
    let (w, h) = rgb.dimensions();
    // Fit inside 640x640 keeping the aspect ratio; pad the rest with black.
    let scale = (DET_SIZE as f32 / w as f32).min(DET_SIZE as f32 / h as f32);
    let (nw, nh) = (((w as f32 * scale).round() as u32).max(1), ((h as f32 * scale).round() as u32).max(1));
    let resized = image::imageops::resize(rgb, nw, nh, image::imageops::FilterType::Triangle);
    let side = DET_SIZE as usize;
    let mut data = vec![0f32; 3 * side * side];
    // Unfilled padding must read as (0 - 127.5) / 128, like a black pixel.
    data.iter_mut().for_each(|v| *v = -127.5 / 128.0);
    for (x, y, p) in resized.enumerate_pixels() {
        for c in 0..3 {
            data[c * side * side + y as usize * side + x as usize] = (p[c] as f32 - 127.5) / 128.0;
        }
    }
    let input = Tensor::from_array(([1usize, 3, side, side], data)).map_err(|e| anyhow!("{e}"))?;
    let outputs = det.run(ort::inputs![input]).map_err(|e| anyhow!("face finder: {e}"))?;
    if outputs.len() < 9 {
        return Err(anyhow!("face finder gave {} outputs, expected 9", outputs.len()));
    }
    let mut cands: Vec<Face> = Vec::new();
    for (i, stride) in [8usize, 16, 32].iter().enumerate() {
        let (_, scores) = outputs[i].try_extract_tensor::<f32>().map_err(|e| anyhow!("{e}"))?;
        let (_, boxes) = outputs[i + 3].try_extract_tensor::<f32>().map_err(|e| anyhow!("{e}"))?;
        let (_, kps) = outputs[i + 6].try_extract_tensor::<f32>().map_err(|e| anyhow!("{e}"))?;
        let cells = side / stride;
        for idx in 0..scores.len() {
            let score = scores[idx];
            if score < DET_SCORE {
                continue;
            }
            // Two anchors per grid cell, row-major.
            let cell = idx / 2;
            let (cx, cy) = (((cell % cells) * stride) as f32, ((cell / cells) * stride) as f32);
            let s = *stride as f32;
            let b = &boxes[idx * 4..idx * 4 + 4];
            let bbox = [(cx - b[0] * s) / scale, (cy - b[1] * s) / scale, (cx + b[2] * s) / scale, (cy + b[3] * s) / scale];
            let k = &kps[idx * 10..idx * 10 + 10];
            let mut pts = [[0f32; 2]; 5];
            for j in 0..5 {
                pts[j] = [(cx + k[j * 2] * s) / scale, (cy + k[j * 2 + 1] * s) / scale];
            }
            cands.push(Face { bbox, score, kps: pts, embedding: Vec::new() });
        }
    }
    Ok(nms(cands))
}

fn iou(a: &[f32; 4], b: &[f32; 4]) -> f32 {
    let (x1, y1) = (a[0].max(b[0]), a[1].max(b[1]));
    let (x2, y2) = (a[2].min(b[2]), a[3].min(b[3]));
    let inter = (x2 - x1).max(0.0) * (y2 - y1).max(0.0);
    let area = |r: &[f32; 4]| (r[2] - r[0]) * (r[3] - r[1]);
    inter / (area(a) + area(b) - inter).max(1e-6)
}

fn nms(mut cands: Vec<Face>) -> Vec<Face> {
    cands.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut keep: Vec<Face> = Vec::new();
    for c in cands {
        if keep.iter().all(|k| iou(&k.bbox, &c.bbox) < NMS_IOU) {
            keep.push(c);
        }
    }
    keep
}

// ── alignment ─────────────────────────────────────────────────────────────────

/// Similarity transform (rotation + uniform scale + shift) taking `src` points
/// onto `dst` in the least-squares sense (Umeyama). Returns [a, b, tx, c, d, ty]
/// for x' = a*x + b*y + tx, y' = c*x + d*y + ty.
fn similarity_transform(src: &[[f32; 2]; 5], dst: &[[f32; 2]; 5]) -> [f32; 6] {
    let n = 5.0;
    let mean = |p: &[[f32; 2]; 5]| {
        let (mut x, mut y) = (0.0, 0.0);
        for q in p { x += q[0]; y += q[1]; }
        [x / n, y / n]
    };
    let (ms, md) = (mean(src), mean(dst));
    let (mut sxx, mut sxy, mut var) = (0.0f32, 0.0f32, 0.0f32);
    for i in 0..5 {
        let (sx, sy) = (src[i][0] - ms[0], src[i][1] - ms[1]);
        let (dx, dy) = (dst[i][0] - md[0], dst[i][1] - md[1]);
        // For a 2-D similarity, a = s*cos, b = -s*sin.
        sxx += sx * dx + sy * dy;
        sxy += sx * dy - sy * dx;
        var += sx * sx + sy * sy;
    }
    let a = sxx / var.max(1e-6);
    let b = sxy / var.max(1e-6);
    // [a -b; b a] maps centred src onto centred dst.
    let tx = md[0] - (a * ms[0] - b * ms[1]);
    let ty = md[1] - (b * ms[0] + a * ms[1]);
    [a, -b, tx, b, a, ty]
}

/// The 112x112 face crop ArcFace expects.
fn align(rgb: &RgbImage, kps: &[[f32; 2]; 5]) -> RgbImage {
    let m = similarity_transform(kps, &ARCFACE_DST);
    // Invert the 2x2 part to map each output pixel back into the picture.
    let det = m[0] * m[4] - m[1] * m[3];
    let (ia, ib, ic, id) = (m[4] / det, -m[1] / det, -m[3] / det, m[0] / det);
    let (w, h) = rgb.dimensions();
    let mut out = RgbImage::new(112, 112);
    for v in 0..112u32 {
        for u in 0..112u32 {
            let (x0, y0) = (u as f32 - m[2], v as f32 - m[5]);
            let (x, y) = (ia * x0 + ib * y0, ic * x0 + id * y0);
            out.put_pixel(u, v, bilinear(rgb, x, y, w, h));
        }
    }
    out
}

fn bilinear(img: &RgbImage, x: f32, y: f32, w: u32, h: u32) -> Rgb<u8> {
    if x < 0.0 || y < 0.0 || x > (w - 1) as f32 || y > (h - 1) as f32 {
        return Rgb([0, 0, 0]);
    }
    let (x0, y0) = (x.floor() as u32, y.floor() as u32);
    let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
    let (fx, fy) = (x - x0 as f32, y - y0 as f32);
    let mut px = [0u8; 3];
    for c in 0..3 {
        let p = |xx, yy| img.get_pixel(xx, yy)[c] as f32;
        let top = p(x0, y0) * (1.0 - fx) + p(x1, y0) * fx;
        let bot = p(x0, y1) * (1.0 - fx) + p(x1, y1) * fx;
        px[c] = (top * (1.0 - fy) + bot * fy).round().clamp(0.0, 255.0) as u8;
    }
    Rgb(px)
}

// ── recognition (ArcFace) ─────────────────────────────────────────────────────

fn embed(rec: &mut Session, crop: &RgbImage) -> Result<Vec<f32>> {
    let mut data = vec![0f32; 3 * 112 * 112];
    for (x, y, p) in crop.enumerate_pixels() {
        for c in 0..3 {
            data[c * 112 * 112 + y as usize * 112 + x as usize] = (p[c] as f32 - 127.5) / 127.5;
        }
    }
    let input = Tensor::from_array(([1usize, 3, 112, 112], data)).map_err(|e| anyhow!("{e}"))?;
    let outputs = rec.run(ort::inputs![input]).map_err(|e| anyhow!("face recognizer: {e}"))?;
    let (_, v) = outputs[0].try_extract_tensor::<f32>().map_err(|e| anyhow!("{e}"))?;
    let mut v = v.to_vec();
    normalize(&mut v);
    Ok(v)
}

/// Move `src` into `dir` (created if needed), never overwriting.
fn move_into(dir: &Path, src: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let dest = crate::tools::image_curate::unique_dest(dir, src);
    if std::fs::rename(src, &dest).is_err() {
        // rename fails across drives: copy, then delete.
        std::fs::copy(src, &dest).and_then(|_| std::fs::remove_file(src))
            .with_context(|| format!("moving {}", src.display()))?;
    }
    Ok(dest)
}

fn images_in(dir: &Path) -> Result<Vec<PathBuf>> {
    if !dir.is_dir() {
        return Err(anyhow!("'{}' is not a folder", dir.display()));
    }
    let mut v = Vec::new();
    crate::tools::image_curate::collect_images(dir, false, &mut v);
    v.sort();
    Ok(v)
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
}

/// Keep only one person: compare every face in every picture in `dir` with the
/// person in the `reference` pictures. With `apply`, pictures without them go
/// to `_not_them` and pictures with no usable face to `_face_unsure`.
pub fn face_match(dir: &Path, reference: &[PathBuf], threshold: f32, apply: bool) -> Result<String> {
    if reference.is_empty() {
        return Err(anyhow!("give at least one reference picture of the person"));
    }
    models()?;
    let mut refs = Vec::new();
    for r in reference {
        let faces = analyze_file(r)?;
        let f = faces.into_iter().next()
            .ok_or_else(|| anyhow!("no clear face in the reference picture {}", r.display()))?;
        refs.push(f.embedding);
    }
    let (mut matched, mut others, mut unsure) = (Vec::new(), Vec::new(), Vec::new());
    for img in images_in(dir)? {
        // A reference picture inside the folder is trivially a match.
        let faces = match analyze_file(&img) {
            Ok(f) => f,
            Err(e) => { unsure.push((img, format!("unreadable: {e}"))); continue; }
        };
        if faces.is_empty() {
            unsure.push((img, "no clear face".to_string()));
            continue;
        }
        let best = faces.iter()
            .flat_map(|f| refs.iter().map(move |r| similarity(&f.embedding, r)))
            .fold(f32::MIN, f32::max);
        let note = format!("{:.2} ({} face{})", best, faces.len(), if faces.len() == 1 { "" } else { "s" });
        if best >= threshold { matched.push((img, note)) } else { others.push((img, note)) }
    }
    let mut report = format!(
        "Face match in {} (threshold {:.2}): {} match, {} not them, {} unsure (no clear face).\n",
        dir.display(), threshold, matched.len(), others.len(), unsure.len());
    for (label, list) in [("NOT THEM", &others), ("UNSURE", &unsure), ("MATCH", &matched)] {
        if !list.is_empty() {
            report.push_str(&format!("\n{}:\n", label));
            for (p, note) in list.iter() {
                report.push_str(&format!("  {}  {}\n", file_name(p), note));
            }
        }
    }
    if apply {
        let (mut moved, mut failed) = (0, 0);
        for (sub, list) in [("_not_them", &others), ("_face_unsure", &unsure)] {
            for (p, _) in list.iter() {
                match move_into(&dir.join(sub), p) { Ok(_) => moved += 1, Err(_) => failed += 1 }
            }
        }
        report.push_str(&format!("\nApplied: moved {} picture(s) into _not_them / _face_unsure{}.",
            moved, if failed > 0 { format!(" ({} failed)", failed) } else { String::new() }));
    } else {
        report.push_str("\nDry run: nothing moved. Call again with apply=true to move the non-matches out.");
    }
    Ok(report)
}

/// Sort by person: group the pictures in `dir` by the main (largest) face.
/// With `apply`, each group goes into `person_1`, `person_2`, … (largest group
/// first) and pictures with no usable face into `_no_face`.
pub fn face_sort(dir: &Path, threshold: f32, apply: bool) -> Result<String> {
    struct Group { centroid: Vec<f32>, members: Vec<(PathBuf, usize)> }
    models()?;
    let mut groups: Vec<Group> = Vec::new();
    let mut no_face = Vec::new();
    let mut unreadable: Vec<String> = Vec::new();
    for img in images_in(dir)? {
        let faces = match analyze_file(&img) {
            Ok(f) => f,
            Err(e) => { unreadable.push(format!("{}: {e}", file_name(&img))); continue; }
        };
        let Some(main) = faces.first() else { no_face.push(img); continue; };
        // Join the most similar group, if it is similar enough; else start one.
        let best = groups.iter().enumerate()
            .map(|(i, g)| (i, similarity(&main.embedding, &g.centroid)))
            .max_by(|a, b| a.1.total_cmp(&b.1));
        match best {
            Some((i, sim)) if sim >= threshold => {
                let g = &mut groups[i];
                let n = g.members.len() as f32;
                for (c, e) in g.centroid.iter_mut().zip(&main.embedding) {
                    *c = (*c * n + e) / (n + 1.0);
                }
                normalize(&mut g.centroid);
                g.members.push((img, faces.len()));
            }
            _ => groups.push(Group { centroid: main.embedding.clone(), members: vec![(img, faces.len())] }),
        }
    }
    groups.sort_by(|a, b| b.members.len().cmp(&a.members.len()));
    let unreadable_note = if unreadable.is_empty() { String::new() } else {
        format!("
Could not read {} picture(s), left in place:
  {}
", unreadable.len(), unreadable.join("
  "))
    };
    let mut report = format!("Sorted {} by main face (threshold {:.2}): {} person group(s), {} with no clear face.\n",
        dir.display(), threshold, groups.len(), no_face.len());
    for (i, g) in groups.iter().enumerate() {
        let group_shots = g.members.iter().filter(|(_, n)| *n > 1).count();
        report.push_str(&format!("\nperson_{} ({} picture{}{}):\n", i + 1, g.members.len(),
            if g.members.len() == 1 { "" } else { "s" },
            if group_shots > 0 { format!(", {} with other people too", group_shots) } else { String::new() }));
        for (p, _) in g.members.iter().take(8) {
            report.push_str(&format!("  {}\n", file_name(p)));
        }
        if g.members.len() > 8 {
            report.push_str(&format!("  … and {} more\n", g.members.len() - 8));
        }
    }
    report.push_str(&unreadable_note);
    if apply {
        let mut failed = 0;
        for (i, g) in groups.iter().enumerate() {
            let sub = dir.join(format!("person_{}", i + 1));
            for (p, _) in &g.members {
                if move_into(&sub, p).is_err() { failed += 1; }
            }
        }
        for p in &no_face {
            if move_into(&dir.join("_no_face"), p).is_err() { failed += 1; }
        }
        report.push_str(&format!("\nApplied: moved into person_N folders{}.",
            if failed > 0 { format!(" ({} failed)", failed) } else { String::new() }));
    } else {
        report.push_str("\nDry run: nothing moved. Call again with apply=true to move each group into its own folder.");
    }
    Ok(report)
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_transform_maps_template_points_onto_themselves() {
        let m = similarity_transform(&ARCFACE_DST, &ARCFACE_DST);
        assert!((m[0] - 1.0).abs() < 1e-4 && m[1].abs() < 1e-4 && m[2].abs() < 1e-3);
    }

    #[test]
    fn the_transform_undoes_scale_rotation_and_shift() {
        // Rotate the template 30 degrees, double it and move it; the transform
        // back must land every point on the template again.
        let (s, c) = (30f32.to_radians().sin(), 30f32.to_radians().cos());
        let mut src = [[0f32; 2]; 5];
        for i in 0..5 {
            let [x, y] = ARCFACE_DST[i];
            src[i] = [2.0 * (c * x - s * y) + 300.0, 2.0 * (s * x + c * y) + 50.0];
        }
        let m = similarity_transform(&src, &ARCFACE_DST);
        for i in 0..5 {
            let [x, y] = src[i];
            let (u, v) = (m[0] * x + m[1] * y + m[2], m[3] * x + m[4] * y + m[5]);
            assert!((u - ARCFACE_DST[i][0]).abs() < 1e-2 && (v - ARCFACE_DST[i][1]).abs() < 1e-2, "point {i}: {u},{v}");
        }
    }

    #[test]
    fn overlapping_detections_collapse_to_the_best_one() {
        let f = |x: f32, s: f32| Face { bbox: [x, 0.0, x + 100.0, 100.0], score: s, kps: [[0.0; 2]; 5], embedding: vec![] };
        let kept = nms(vec![f(0.0, 0.6), f(5.0, 0.9), f(300.0, 0.7)]);
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].score, 0.9);
    }

    /// Runs the real models on a real photo when they are installed; run with
    /// `cargo test -- --ignored faces_live`.
    #[test]
    #[ignore = "needs the buffalo_l models (BOW_FACE_MODELS) and a photo in BOW_FACE_TEST_IMAGE"]
    fn faces_live() {
        let img = std::env::var("BOW_FACE_TEST_IMAGE").expect("BOW_FACE_TEST_IMAGE");
        let faces = analyze_file(Path::new(&img)).expect("analyze");
        assert!(!faces.is_empty(), "no face found");
        let n: f32 = faces[0].embedding.iter().map(|x| x * x).sum();
        assert!((n - 1.0).abs() < 1e-3);
    }
}

#[cfg(test)]
mod calibrate {
    use super::*;

    fn largest(dir: &str) -> Vec<(String, Vec<f32>)> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_file() {
                if let Ok(f) = analyze_file(&p) {
                    if let Some(face) = f.into_iter().next() {
                        out.push((p.file_name().unwrap().to_string_lossy().to_string(), face.embedding));
                    }
                }
            }
        }
        out
    }

    /// Similarities within one person's set and between two people's sets.
    /// `cargo test -- --ignored faces_calibrate --nocapture` with
    /// BOW_FACE_SET_A / BOW_FACE_SET_B pointing at two folders.
    #[test]
    #[ignore = "needs the models and two photo folders"]
    fn faces_calibrate() {
        let a = largest(&std::env::var("BOW_FACE_SET_A").unwrap());
        let b = largest(&std::env::var("BOW_FACE_SET_B").unwrap());
        let mut within = Vec::new();
        for i in 0..a.len() { for j in i + 1..a.len() { within.push(similarity(&a[i].1, &a[j].1)); } }
        let mut between = Vec::new();
        for x in &a { for y in &b { between.push(similarity(&x.1, &y.1)); } }
        let stats = |v: &mut Vec<f32>| { v.sort_by(|p, q| p.total_cmp(q)); (v[0], v[v.len() / 10], v[v.len() / 2], v[v.len() * 9 / 10], v[v.len() - 1]) };
        println!("faces found: A {} B {}", a.len(), b.len());
        println!("same person  (min, 10%, median, 90%, max): {:?}", stats(&mut within));
        println!("different    (min, 10%, median, 90%, max): {:?}", stats(&mut between));
    }
}
