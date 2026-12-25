//! Pure-Rust CPU Z-buffer studio renderer for 3D mesh files (`.stl`, `.obj`, `.glb`).
//!
//! Renders binary & ASCII STL, Wavefront OBJ, and binary glTF 2.0 (GLB) meshes without requiring
//! OpenGL/Vulkan/DirectX drivers inside the headless worker process. Uses a bounding-box auto-fit
//! three-quarter isometric studio camera, two-point directional + hemisphere lighting with
//! Blinn-Phong specular highlights, and a soft dark studio backdrop.

use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

use image::RgbaImage;

use super::{DecodedPreview, MAX_FULL_READ, read_head};

/// Maximum triangles rasterized per preview (protects memory/time on huge 3D scans).
const MAX_TRIANGLES: usize = 500_000;
/// Default canvas size (capped to `max_side` and 1024px so software rasterization stays < 40 ms).
const MAX_RENDER_SIDE: u32 = 1024;

#[derive(Clone, Copy, Debug)]
struct Vec3 {
    x: f32,
    y: f32,
    z: f32,
}

impl Vec3 {
    const fn new(x: f32, y: f32, z: f32) -> Self {
        Self { x, y, z }
    }

    fn sub(self, o: Self) -> Self {
        Self::new(self.x - o.x, self.y - o.y, self.z - o.z)
    }

    fn dot(self, o: Self) -> f32 {
        self.x * o.x + self.y * o.y + self.z * o.z
    }

    fn cross(self, o: Self) -> Self {
        Self::new(
            self.y * o.z - self.z * o.y,
            self.z * o.x - self.x * o.z,
            self.x * o.y - self.y * o.x,
        )
    }

    fn length(self) -> f32 {
        self.dot(self).sqrt()
    }

    fn normalize(self) -> Self {
        let len = self.length();
        if len > 1e-8 {
            Self::new(self.x / len, self.y / len, self.z / len)
        } else {
            Self::new(0.0, 0.0, 1.0)
        }
    }
}

struct MeshData {
    format_name: &'static str,
    triangles: Vec<[Vec3; 3]>,
    vertex_count: usize,
    total_triangles: usize,
}

/// Decodes and renders a 3D mesh file (`.stl`, `.obj`, or `.glb`).
pub(crate) fn decode(path: &Path, ext: &str, max_side: u32) -> Result<DecodedPreview, String> {
    let mesh = match ext {
        "stl" => parse_stl(path)?,
        "obj" => parse_obj(path)?,
        "glb" => parse_glb(path)?,
        _ => return Err(format!("unsupported 3D format '.{ext}'")),
    };
    if mesh.triangles.is_empty() {
        return Err(format!("{} contains no triangles", mesh.format_name));
    }

    let (min_v, max_v) = mesh_bounds(&mesh.triangles)?;
    let side = max_side.clamp(256, MAX_RENDER_SIDE);
    let width = side;
    let height = ((f32::from(side as u16) * 0.78).round() as u32).max(200);
    let image = rasterize_studio(&mesh.triangles, min_v, max_v, width, height);

    let dx = (max_v.x - min_v.x).abs();
    let dy = (max_v.y - min_v.y).abs();
    let dz = (max_v.z - min_v.z).abs();
    let meta = vec![
        ("Format".to_owned(), mesh.format_name.to_owned()),
        ("Triangles".to_owned(), format_count(mesh.total_triangles)),
        ("Vertices".to_owned(), format_count(mesh.vertex_count)),
        ("Bounds".to_owned(), format!("{dx:.1} × {dy:.1} × {dz:.1}")),
    ];

    Ok(DecodedPreview {
        image,
        page: 0,
        pages: 1,
        meta,
    })
}

fn format_count(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out.chars().rev().collect()
}

fn mesh_bounds(tris: &[[Vec3; 3]]) -> Result<(Vec3, Vec3), String> {
    let mut mn = Vec3::new(f32::INFINITY, f32::INFINITY, f32::INFINITY);
    let mut mx = Vec3::new(f32::NEG_INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
    for tri in tris {
        for v in tri {
            if !v.x.is_finite() || !v.y.is_finite() || !v.z.is_finite() {
                continue;
            }
            mn.x = mn.x.min(v.x);
            mn.y = mn.y.min(v.y);
            mn.z = mn.z.min(v.z);
            mx.x = mx.x.max(v.x);
            mx.y = mx.y.max(v.y);
            mx.z = mx.z.max(v.z);
        }
    }
    if !mn.x.is_finite() || !mx.x.is_finite() {
        return Err("3D mesh contains no finite vertex coordinates".to_owned());
    }
    Ok((mn, mx))
}

// ───────────────────────── STL Parser ─────────────────────────

fn parse_stl(path: &Path) -> Result<MeshData, String> {
    let bytes = read_head(path, MAX_FULL_READ)?;
    if bytes.len() < 15 {
        return Err("STL file too small".to_owned());
    }
    // Check binary STL: exact length 84 + 50 * tri_count (also handles trailing padding).
    let looks_binary = if bytes.len() >= 84 {
        let count = u64::from(u32::from_le_bytes([
            bytes[80], bytes[81], bytes[82], bytes[83],
        ]));
        let expected = 84u64.saturating_add(count.saturating_mul(50));
        count > 0 && (expected == bytes.len() as u64 || !bytes.starts_with(b"solid"))
    } else {
        false
    };

    if looks_binary {
        parse_stl_binary(&bytes)
    } else {
        parse_stl_ascii(&bytes).or_else(|_| parse_stl_binary(&bytes))
    }
}

fn parse_stl_binary(bytes: &[u8]) -> Result<MeshData, String> {
    if bytes.len() < 84 {
        return Err("truncated binary STL".to_owned());
    }
    let count = u32::from_le_bytes([bytes[80], bytes[81], bytes[82], bytes[83]]) as usize;
    let available = (bytes.len() - 84) / 50;
    let total = count.min(available);
    if total == 0 {
        return Err("binary STL has zero facets".to_owned());
    }
    let stride = (total / MAX_TRIANGLES).max(1);
    let mut triangles = Vec::with_capacity((total / stride).min(MAX_TRIANGLES));
    let mut i = 0usize;
    while i < total && triangles.len() < MAX_TRIANGLES {
        let base = 84 + i * 50;
        // Skip 12-byte normal; read 3 vertices (each 3 × f32 LE).
        let v0 = read_vec3_le(&bytes[base + 12..base + 24]);
        let v1 = read_vec3_le(&bytes[base + 24..base + 36]);
        let v2 = read_vec3_le(&bytes[base + 36..base + 48]);
        triangles.push([v0, v1, v2]);
        i += stride;
    }
    Ok(MeshData {
        format_name: "STL 3D Mesh (Binary)",
        vertex_count: total.saturating_mul(3),
        total_triangles: total,
        triangles,
    })
}

fn parse_stl_ascii(bytes: &[u8]) -> Result<MeshData, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not UTF-8 ASCII STL: {e}"))?;
    let mut triangles = Vec::new();
    let mut verts = [Vec3::new(0.0, 0.0, 0.0); 3];
    let mut vi = 0usize;
    let mut total = 0usize;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed
            .strip_prefix("vertex ")
            .or_else(|| trimmed.strip_prefix("vertex\t"))
        {
            let mut nums = rest
                .split_whitespace()
                .filter_map(|s| s.parse::<f32>().ok());
            if let (Some(x), Some(y), Some(z)) = (nums.next(), nums.next(), nums.next()) {
                verts[vi] = Vec3::new(x, y, z);
                vi += 1;
                if vi == 3 {
                    total += 1;
                    if triangles.len() < MAX_TRIANGLES {
                        triangles.push(verts);
                    }
                    vi = 0;
                }
            }
        }
    }
    if triangles.is_empty() {
        return Err("ASCII STL contains no facets".to_owned());
    }
    Ok(MeshData {
        format_name: "STL 3D Mesh (ASCII)",
        vertex_count: total.saturating_mul(3),
        total_triangles: total,
        triangles,
    })
}

fn read_vec3_le(b: &[u8]) -> Vec3 {
    let x = f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let y = f32::from_le_bytes([b[4], b[5], b[6], b[7]]);
    let z = f32::from_le_bytes([b[8], b[9], b[10], b[11]]);
    Vec3::new(x, y, z)
}

// ───────────────────────── Wavefront OBJ Parser ─────────────────────────

fn parse_obj(path: &Path) -> Result<MeshData, String> {
    let file = File::open(path).map_err(|e| format!("open OBJ failed: {e}"))?;
    let mut reader = BufReader::new(file.take(MAX_FULL_READ));
    let mut vertices: Vec<Vec3> = Vec::new();
    let mut triangles: Vec<[Vec3; 3]> = Vec::new();
    let mut total_triangles = 0usize;
    let mut face_idx: Vec<usize> = Vec::with_capacity(8);
    let mut line = String::new();

    for _ in 0..3_000_000 {
        line.clear();
        let Ok(n) = (&mut reader).take(64 * 1024).read_line(&mut line) else {
            break;
        };
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("v ") {
            let mut nums = rest
                .split_whitespace()
                .filter_map(|s| s.parse::<f32>().ok());
            if let (Some(x), Some(y), Some(z)) = (nums.next(), nums.next(), nums.next())
                && x.is_finite()
                && y.is_finite()
                && z.is_finite()
            {
                vertices.push(Vec3::new(x, y, z));
            }
        } else if let Some(rest) = trimmed.strip_prefix("f ") {
            face_idx.clear();
            let vlen = isize::try_from(vertices.len()).unwrap_or(isize::MAX);
            for tok in rest.split_whitespace() {
                let first = tok.split('/').next().unwrap_or("");
                if let Ok(raw) = first.parse::<isize>() {
                    let resolved = match raw.cmp(&0) {
                        std::cmp::Ordering::Greater => (raw - 1) as usize,
                        std::cmp::Ordering::Less => {
                            let Some(idx) =
                                vlen.checked_add(raw).and_then(|v| usize::try_from(v).ok())
                            else {
                                continue;
                            };
                            idx
                        }
                        std::cmp::Ordering::Equal => continue,
                    };
                    if resolved < vertices.len() {
                        face_idx.push(resolved);
                    }
                }
            }
            if face_idx.len() >= 3 {
                let v0 = vertices[face_idx[0]];
                for pair in face_idx[1..].windows(2) {
                    total_triangles += 1;
                    if triangles.len() < MAX_TRIANGLES {
                        triangles.push([v0, vertices[pair[0]], vertices[pair[1]]]);
                    }
                }
            }
        }
    }

    if triangles.is_empty() {
        return Err("OBJ contains no renderable faces".to_owned());
    }
    Ok(MeshData {
        format_name: "Wavefront OBJ",
        vertex_count: vertices.len(),
        total_triangles,
        triangles,
    })
}

// ───────────────────────── Binary glTF 2.0 (GLB) Parser ─────────────────────────

#[expect(
    clippy::too_many_lines,
    reason = "parses GLB header, JSON/BIN chunks, and accessor views cleanly in one pass"
)]
fn parse_glb(path: &Path) -> Result<MeshData, String> {
    let bytes = read_head(path, MAX_FULL_READ)?;
    if bytes.len() < 28 || &bytes[0..4] != b"glTF" {
        return Err("not a valid GLB (glTF 2.0 binary) file".to_owned());
    }
    let version = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if version != 2 {
        return Err(format!("unsupported glTF version {version}"));
    }

    let mut pos = 12usize;
    let mut json_chunk: Option<&[u8]> = None;
    let mut bin_chunk: Option<&[u8]> = None;
    while pos + 8 <= bytes.len() {
        let chunk_len =
            u32::from_le_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
                as usize;
        let chunk_type = &bytes[pos + 4..pos + 8];
        let start = pos + 8;
        let end = start.saturating_add(chunk_len).min(bytes.len());
        if chunk_type == b"JSON" && json_chunk.is_none() {
            json_chunk = Some(&bytes[start..end]);
        } else if chunk_type == b"BIN\0" && bin_chunk.is_none() {
            bin_chunk = Some(&bytes[start..end]);
        }
        pos = end;
    }

    let json_bytes = json_chunk.ok_or_else(|| "GLB missing JSON chunk".to_owned())?;
    let bin = bin_chunk.ok_or_else(|| "GLB missing BIN chunk".to_owned())?;
    let root: serde_json::Value =
        serde_json::from_slice(json_bytes).map_err(|e| format!("GLB JSON invalid: {e}"))?;

    let accessors = root
        .get("accessors")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "GLB has no accessors".to_owned())?;
    let buffer_views = root
        .get("bufferViews")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "GLB has no bufferViews".to_owned())?;
    let meshes = root
        .get("meshes")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "GLB has no meshes".to_owned())?;

    let mut triangles: Vec<[Vec3; 3]> = Vec::new();
    let mut total_verts = 0usize;
    let mut total_tris = 0usize;

    for mesh in meshes {
        let Some(prims) = mesh.get("primitives").and_then(serde_json::Value::as_array) else {
            continue;
        };
        for prim in prims {
            // Mode 4 (default) is TRIANGLES.
            let mode = prim
                .get("mode")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(4);
            if mode != 4 {
                continue;
            }
            let Some(pos_acc_idx) = prim
                .get("attributes")
                .and_then(|a| a.get("POSITION"))
                .and_then(serde_json::Value::as_u64)
                .map(|v| v as usize)
            else {
                continue;
            };
            let Some(positions) = read_glb_vec3(accessors, buffer_views, bin, pos_acc_idx) else {
                continue;
            };
            total_verts += positions.len();

            if let Some(idx_acc) = prim
                .get("indices")
                .and_then(serde_json::Value::as_u64)
                .map(|v| v as usize)
            {
                if let Some(indices) = read_glb_indices(accessors, buffer_views, bin, idx_acc) {
                    for &[i0, i1, i2] in indices.as_chunks::<3>().0 {
                        if i0 < positions.len() && i1 < positions.len() && i2 < positions.len() {
                            total_tris += 1;
                            if triangles.len() < MAX_TRIANGLES {
                                triangles.push([positions[i0], positions[i1], positions[i2]]);
                            }
                        }
                    }
                }
            } else {
                for &[p0, p1, p2] in positions.as_chunks::<3>().0 {
                    total_tris += 1;
                    if triangles.len() < MAX_TRIANGLES {
                        triangles.push([p0, p1, p2]);
                    }
                }
            }
        }
    }

    if triangles.is_empty() {
        return Err("GLB contains no triangle meshes".to_owned());
    }
    Ok(MeshData {
        format_name: "glTF 2.0 Binary (GLB)",
        vertex_count: total_verts,
        total_triangles: total_tris,
        triangles,
    })
}

fn accessor_slice<'a>(
    accessors: &[serde_json::Value],
    buffer_views: &[serde_json::Value],
    bin: &'a [u8],
    acc_idx: usize,
) -> Option<(&'a [u8], usize, usize, u64)> {
    let acc = accessors.get(acc_idx)?;
    let bv_idx = acc.get("bufferView")?.as_u64()? as usize;
    let bv = buffer_views.get(bv_idx)?;
    let count = acc.get("count")?.as_u64()? as usize;
    let comp_type = acc.get("componentType")?.as_u64()?;
    let bv_offset = bv
        .get("byteOffset")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0) as usize;
    let acc_offset = acc
        .get("byteOffset")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0) as usize;
    let stride = bv
        .get("byteStride")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0) as usize;
    let start = bv_offset.checked_add(acc_offset)?;
    Some((bin.get(start..)?, count, stride, comp_type))
}

fn read_glb_vec3(
    accessors: &[serde_json::Value],
    buffer_views: &[serde_json::Value],
    bin: &[u8],
    acc_idx: usize,
) -> Option<Vec<Vec3>> {
    let (slice, count, stride, comp_type) = accessor_slice(accessors, buffer_views, bin, acc_idx)?;
    if comp_type != 5126 {
        return None; // FLOAT
    }
    let step = stride.max(12);
    let mut out = Vec::with_capacity(count.min(MAX_TRIANGLES * 3));
    for i in 0..count {
        let off = i.checked_mul(step)?;
        let end = off.checked_add(12)?;
        let chunk = slice.get(off..end)?;
        out.push(read_vec3_le(chunk));
    }
    Some(out)
}

fn read_glb_indices(
    accessors: &[serde_json::Value],
    buffer_views: &[serde_json::Value],
    bin: &[u8],
    acc_idx: usize,
) -> Option<Vec<usize>> {
    let (slice, count, stride, comp_type) = accessor_slice(accessors, buffer_views, bin, acc_idx)?;
    let elem = match comp_type {
        5121 => 1usize, // UNSIGNED_BYTE
        5123 => 2usize, // UNSIGNED_SHORT
        5125 => 4usize, // UNSIGNED_INT
        _ => return None,
    };
    let step = stride.max(elem);
    let mut out = Vec::with_capacity(count.min(MAX_TRIANGLES * 3));
    for i in 0..count {
        let off = i.checked_mul(step)?;
        let idx = match comp_type {
            5121 => usize::from(*slice.get(off)?),
            5123 => {
                let end = off.checked_add(2)?;
                let b = slice.get(off..end)?;
                usize::from(u16::from_le_bytes([b[0], b[1]]))
            }
            5125 => {
                let end = off.checked_add(4)?;
                let b = slice.get(off..end)?;
                u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize
            }
            _ => return None,
        };
        out.push(idx);
    }
    Some(out)
}

// ───────────────────────── Studio Z-Buffer Software Rasterizer ─────────────────────────

#[expect(
    clippy::too_many_lines,
    reason = "self-contained orthographic Z-buffer rasterizer with studio lighting"
)]
fn rasterize_studio(
    triangles: &[[Vec3; 3]],
    min_v: Vec3,
    max_v: Vec3,
    width: u32,
    height: u32,
) -> RgbaImage {
    let mut img = RgbaImage::new(width, height);
    let w = width as usize;
    let h = height as usize;
    let raw: &mut [u8] = img.as_mut();

    // Subtle dark studio gradient backdrop (direct slice writes for speed).
    let cx = width as f32 * 0.5;
    let cy = height as f32 * 0.45;
    let inv_max_r = 1.0 / (cx * cx + cy * cy).sqrt().max(1.0);
    for y in 0..h {
        let dy = y as f32 - cy;
        let dy2 = dy * dy;
        let row_base = y * w * 4;
        for x in 0..w {
            let dx = x as f32 - cx;
            let t = ((dx * dx + dy2).sqrt() * inv_max_r).clamp(0.0, 1.0);
            let o = row_base + x * 4;
            raw[o] = (38.0 - 17.0 * t) as u8;
            raw[o + 1] = (42.0 - 19.0 * t) as u8;
            raw[o + 2] = (52.0 - 22.0 * t) as u8;
            raw[o + 3] = 255;
        }
    }

    let center = Vec3::new(
        min_v.x.midpoint(max_v.x),
        min_v.y.midpoint(max_v.y),
        min_v.z.midpoint(max_v.z),
    );

    // Three-quarter studio camera basis (Z-up / Y-up friendly isometric angle).
    let yaw: f32 = 0.68; // ~39°
    let pitch: f32 = 0.46; // ~26°
    let (sy, cy_a) = yaw.sin_cos();
    let (sp, cp) = pitch.sin_cos();
    let project_cam = |v: Vec3| -> Vec3 {
        let p = v.sub(center);
        // Rotate around Y (yaw), then X (pitch).
        let x1 = p.x * cy_a + p.z * sy;
        let z1 = -p.x * sy + p.z * cy_a;
        let y2 = p.y * cp - z1 * sp;
        let z2 = p.y * sp + z1 * cp;
        Vec3::new(x1, y2, z2)
    };

    // Measure projected 2D extents so the model fills 80% of the canvas cleanly without clipping.
    let (mut min_u, mut max_u) = (f32::INFINITY, f32::NEG_INFINITY);
    let (mut min_v2, mut max_v2) = (f32::INFINITY, f32::NEG_INFINITY);
    for tri in triangles {
        for &v in tri {
            let c = project_cam(v);
            min_u = min_u.min(c.x);
            max_u = max_u.max(c.x);
            min_v2 = min_v2.min(c.y);
            max_v2 = max_v2.max(c.y);
        }
    }
    let span_x = (max_u - min_u).max(1e-5);
    let span_y = (max_v2 - min_v2).max(1e-5);
    let pad = 0.82;
    let scale = ((width as f32 * pad) / span_x).min((height as f32 * pad) / span_y);
    let mid_x = min_u.midpoint(max_u);
    let mid_y = min_v2.midpoint(max_v2);
    let off_x = width as f32 * 0.5;
    let off_y = height as f32 * 0.5;

    // Two studio lights + view direction in camera space (+Z points toward viewer).
    let key_light = Vec3::new(-0.48, 0.65, 0.58).normalize();
    let fill_light = Vec3::new(0.65, -0.25, 0.71).normalize();
    let view_dir = Vec3::new(0.0, 0.0, 1.0);
    let half_key = Vec3::new(
        key_light.x + view_dir.x,
        key_light.y + view_dir.y,
        key_light.z + view_dir.z,
    )
    .normalize();

    let mut zbuf = vec![f32::NEG_INFINITY; w * h];

    for tri in triangles {
        let c0 = project_cam(tri[0]);
        let c1 = project_cam(tri[1]);
        let c2 = project_cam(tri[2]);

        let e1 = c1.sub(c0);
        let e2 = c2.sub(c0);
        let mut normal = e1.cross(e2).normalize();
        // Two-sided shading so models with inverted winding still look solid and studio-lit.
        if normal.z < 0.0 {
            normal = Vec3::new(-normal.x, -normal.y, -normal.z);
        }

        let ndotl_key = normal.dot(key_light).max(0.0);
        let ndotl_fill = normal.dot(fill_light).max(0.0);
        let spec = normal.dot(half_key).max(0.0).powf(28.0) * 0.35;
        let hemi = (normal.y * 0.5 + 0.5) * 0.14 + 0.12;

        // Studio satin aluminum-clay material.
        let r = ((hemi + ndotl_key * 0.72 + ndotl_fill * 0.20) * 198.0 + spec * 245.0)
            .clamp(0.0, 255.0) as u8;
        let g = ((hemi + ndotl_key * 0.70 + ndotl_fill * 0.24) * 210.0 + spec * 248.0)
            .clamp(0.0, 255.0) as u8;
        let b = ((hemi + ndotl_key * 0.66 + ndotl_fill * 0.30) * 230.0 + spec * 255.0)
            .clamp(0.0, 255.0) as u8;
        let color = [r, g, b, 255u8];

        let s0 = (
            (c0.x - mid_x) * scale + off_x,
            off_y - (c0.y - mid_y) * scale,
            c0.z,
        );
        let s1 = (
            (c1.x - mid_x) * scale + off_x,
            off_y - (c1.y - mid_y) * scale,
            c1.z,
        );
        let s2 = (
            (c2.x - mid_x) * scale + off_x,
            off_y - (c2.y - mid_y) * scale,
            c2.z,
        );

        let area = edge_fn(s0, s1, (s2.0, s2.1));
        if area.abs() < 1e-4 {
            continue;
        }
        let inv_area = 1.0 / area;

        let x0 = s0.0.min(s1.0).min(s2.0).floor().max(0.0) as i32;
        let x1 = s0.0.max(s1.0).max(s2.0).ceil().min((width - 1) as f32) as i32;
        let y0 = s0.1.min(s1.1).min(s2.1).floor().max(0.0) as i32;
        let y1 = s0.1.max(s1.1).max(s2.1).ceil().min((height - 1) as f32) as i32;

        for py in y0..=y1 {
            let fy = py as f32 + 0.5;
            let row_off = (py as usize) * w;
            for px in x0..=x1 {
                let fx = px as f32 + 0.5;
                let w0 = edge_fn(s1, s2, (fx, fy)) * inv_area;
                let w1 = edge_fn(s2, s0, (fx, fy)) * inv_area;
                let w2 = 1.0 - w0 - w1;
                if w0 >= 0.0 && w1 >= 0.0 && w2 >= 0.0 {
                    let z = w0 * s0.2 + w1 * s1.2 + w2 * s2.2;
                    let idx = row_off + (px as usize);
                    if z > zbuf[idx] {
                        zbuf[idx] = z;
                        let o = idx * 4;
                        raw[o..o + 4].copy_from_slice(&color);
                    }
                }
            }
        }
    }

    img
}

#[inline]
fn edge_fn(a: (f32, f32, f32), b: (f32, f32, f32), p: (f32, f32)) -> f32 {
    (p.0 - a.0) * (b.1 - a.1) - (p.1 - a.1) * (b.0 - a.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit_cube_tris() -> Vec<[Vec3; 3]> {
        let v = [
            Vec3::new(-1.0, -1.0, -1.0),
            Vec3::new(1.0, -1.0, -1.0),
            Vec3::new(1.0, 1.0, -1.0),
            Vec3::new(-1.0, 1.0, -1.0),
            Vec3::new(-1.0, -1.0, 1.0),
            Vec3::new(1.0, -1.0, 1.0),
            Vec3::new(1.0, 1.0, 1.0),
            Vec3::new(-1.0, 1.0, 1.0),
        ];
        let idx = [
            [0, 1, 2],
            [0, 2, 3],
            [4, 6, 5],
            [4, 7, 6],
            [0, 4, 5],
            [0, 5, 1],
            [2, 6, 7],
            [2, 7, 3],
            [0, 3, 7],
            [0, 7, 4],
            [1, 5, 6],
            [1, 6, 2],
        ];
        idx.iter().map(|i| [v[i[0]], v[i[1]], v[i[2]]]).collect()
    }

    #[test]
    fn renders_binary_stl_and_obj_cubes_non_blank() {
        let dir = tempfile::tempdir().unwrap();
        let tris = unit_cube_tris();

        // Write binary STL
        let stl_path = dir.path().join("cube.stl");
        let mut stl = vec![0u8; 80];
        stl.extend_from_slice(&(tris.len() as u32).to_le_bytes());
        for tri in &tris {
            stl.extend_from_slice(&[0u8; 12]); // normal
            for v in tri {
                stl.extend_from_slice(&v.x.to_le_bytes());
                stl.extend_from_slice(&v.y.to_le_bytes());
                stl.extend_from_slice(&v.z.to_le_bytes());
            }
            stl.extend_from_slice(&0u16.to_le_bytes());
        }
        std::fs::write(&stl_path, &stl).unwrap();
        let stl_res = decode(&stl_path, "stl", 320).expect("STL renders");
        assert!(
            stl_res
                .meta
                .iter()
                .any(|(k, v)| k == "Triangles" && v == "12")
        );
        // Center pixel must be brighter than the dark studio backdrop!
        let center = stl_res.image.get_pixel(160, stl_res.image.height() / 2);
        assert!(
            center.0[0] > 60,
            "expected lit cube at center, got {:?}",
            center.0
        );

        // Write OBJ
        let obj_path = dir.path().join("cube.obj");
        let obj_text = "\
v -1 -1 -1
v 1 -1 -1
v 1 1 -1
v -1 1 -1
v -1 -1 1
v 1 -1 1
v 1 1 1
v -1 1 1
f 1 2 3 4
f 5 6 7 8
f 1 2 6 5
f 3 4 8 7
";
        std::fs::write(&obj_path, obj_text).unwrap();
        let obj_res = decode(&obj_path, "obj", 320).expect("OBJ renders");
        assert!(
            obj_res
                .meta
                .iter()
                .any(|(k, v)| k == "Triangles" && v == "8")
        );
    }

    #[test]
    fn renders_binary_glb_triangle() {
        let dir = tempfile::tempdir().unwrap();
        let glb_path = dir.path().join("tri.glb");

        let mut bin = Vec::new();
        for p in [[-1.0f32, -1.0, 0.0], [1.0, -1.0, 0.0], [0.0, 1.0, 0.0]] {
            for f in p {
                bin.extend_from_slice(&f.to_le_bytes());
            }
        }
        let json = format!(
            r#"{{"asset":{{"version":"2.0"}},"buffers":[{{"byteLength":{}}}],"bufferViews":[{{"buffer":0,"byteOffset":0,"byteLength":{}}}],"accessors":[{{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3"}}],"meshes":[{{"primitives":[{{"attributes":{{"POSITION":0}}}}]}}]}}"#,
            bin.len(),
            bin.len()
        );
        let mut json_bytes = json.into_bytes();
        while json_bytes.len() % 4 != 0 {
            json_bytes.push(b' ');
        }
        while bin.len() % 4 != 0 {
            bin.push(0);
        }
        let total = 12 + 8 + json_bytes.len() + 8 + bin.len();
        let mut glb = Vec::with_capacity(total);
        glb.extend_from_slice(b"glTF");
        glb.extend_from_slice(&2u32.to_le_bytes());
        glb.extend_from_slice(&(total as u32).to_le_bytes());
        glb.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
        glb.extend_from_slice(b"JSON");
        glb.extend_from_slice(&json_bytes);
        glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
        glb.extend_from_slice(b"BIN\0");
        glb.extend_from_slice(&bin);
        std::fs::write(&glb_path, &glb).unwrap();

        let res = decode(&glb_path, "glb", 320).expect("GLB renders");
        assert!(res.meta.iter().any(|(k, v)| k == "Triangles" && v == "1"));
    }
}
