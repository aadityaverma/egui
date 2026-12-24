//! The helper's 3D mascot (B6): a procedural mesh drawn with an `egui_glow` paint callback,
//! driven by [`HelperAgent`](super::helper_agent::HelperAgent) state, position and speech level.
//!
//! Everything that decides how it looks is plain Rust and tested without a GPU:
//! [`pose`] maps the helper's state to animation parameters and [`mesh`] builds the model
//! (a body sphere, two eyes, a mouth and a halo ring; a few hundred triangles, no asset).
//! The GL part ([`MascotGl`], `glow` feature) only uploads the mesh once and sets uniforms.
//!
//! Per state (B-lanes design notes, B6):
//! - Idle: bobbing, blinking, eyes following the pointer;
//! - Listening: a pulsing halo;
//! - Thinking: spinning in place;
//! - pointing (moving to, highlighting or confirming a target): tilting toward it;
//! - speech (any state): the mouth and the glow follow the speech level, with a little squash.

use egui::{Pos2, Vec2};

/// What the mascot is doing, from the helper's state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Idle,
    Listening,
    Thinking,
    Pointing,
}

/// Inputs for one frame.
#[derive(Clone, Copy, Debug)]
pub struct Input {
    pub mode: Mode,
    /// Speech level, 0..=1.
    pub rms: f32,
    /// Seconds, any origin.
    pub time: f32,
    /// Where the mascot is on screen.
    pub pos: Pos2,
    /// What the eyes follow when idle (the pointer), if known.
    pub look_at: Option<Pos2>,
    /// The highlighted target's centre while pointing.
    pub target: Option<Pos2>,
}

/// Animation parameters for the mesh. Angles in radians; all finite.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pose {
    /// Vertical offset, in body radii.
    pub bob: f32,
    /// Vertical stretch (1 = round); the width shrinks to keep the volume.
    pub squash: f32,
    pub yaw: f32,
    pub pitch: f32,
    pub roll: f32,
    /// Pupil offset, each in -1..=1.
    pub eye: Vec2,
    /// 0 open .. 1 closed.
    pub blink: f32,
    /// 0 closed .. 1 wide open.
    pub mouth: f32,
    /// Extra brightness, 0..=1.
    pub glow: f32,
    /// Halo opacity, 0..=1 (0 hides it).
    pub halo: f32,
    /// Halo radius factor.
    pub halo_scale: f32,
}

const BLINK_EVERY: f32 = 3.7;
const BLINK_FOR: f32 = 0.14;

fn finite(x: f32) -> f32 {
    if x.is_finite() { x } else { 0.0 }
}

/// A direction from `from` to `to`, each axis in -1..=1, reaching 1 at `reach` pixels.
fn toward(from: Pos2, to: Pos2, reach: f32) -> Vec2 {
    let d = to - from;
    Vec2::new(
        (finite(d.x) / reach).clamp(-1.0, 1.0),
        (finite(d.y) / reach).clamp(-1.0, 1.0),
    )
}

pub fn pose(input: &Input) -> Pose {
    let t = finite(input.time);
    let rms = finite(input.rms).clamp(0.0, 1.0);
    let mut p = Pose {
        bob: 0.0,
        squash: 1.0,
        yaw: 0.0,
        pitch: 0.0,
        roll: 0.0,
        eye: Vec2::ZERO,
        blink: 0.0,
        mouth: rms,
        glow: 0.8 * rms,
        halo: 0.0,
        halo_scale: 1.0,
    };
    match input.mode {
        Mode::Idle => {
            p.bob = 0.06 * (t * 2.0).sin();
            if let Some(at) = input.look_at {
                p.eye = toward(input.pos, at, 300.0);
                p.yaw = 0.25 * p.eye.x;
                p.pitch = 0.15 * p.eye.y;
            }
            if t.rem_euclid(BLINK_EVERY) < BLINK_FOR {
                p.blink = 1.0;
            }
        }
        Mode::Listening => {
            let pulse = 0.5 + 0.5 * (t * 6.0).sin();
            p.halo = 0.5 + 0.5 * pulse;
            p.halo_scale = 1.0 + 0.12 * pulse;
            p.eye = Vec2::new(0.0, -0.3);
        }
        Mode::Thinking => {
            p.yaw = (t * 3.0).rem_euclid(std::f32::consts::TAU);
            p.eye = Vec2::new(0.4, -0.8);
        }
        Mode::Pointing => {
            if let Some(target) = input.target {
                let d = toward(input.pos, target, 200.0);
                p.yaw = 0.6 * d.x;
                p.pitch = 0.4 * d.y;
                p.roll = -0.25 * d.x;
                p.eye = d;
            }
        }
    }
    p.squash = 1.0 + 0.08 * rms;
    p
}

/// One vertex: position, normal, part.
pub type Vertex = [f32; 7];

/// Which part a vertex belongs to (the shader animates each part its own way).
pub const BODY: f32 = 0.0;
pub const EYE: f32 = 1.0;
pub const MOUTH: f32 = 2.0;
pub const HALO: f32 = 3.0;

/// Eye centre height and mouth centre (in body radii); the shader scales around these.
pub const EYE_Y: f32 = 0.22;
pub const MOUTH_Y: f32 = -0.32;

pub struct Mesh {
    pub vertices: Vec<Vertex>,
    pub indices: Vec<u16>,
    /// `(first index, index count)` per part, drawn in this order: halo, body, eyes, mouth.
    pub ranges: [(usize, usize); 4],
}

fn ellipsoid(out: &mut Mesh, centre: [f32; 3], radii: [f32; 3], rings: u16, segs: u16, part: f32) {
    let base = out.vertices.len() as u16;
    for r in 0..=rings {
        let v = r as f32 / rings as f32;
        let phi = v * std::f32::consts::PI;
        for s in 0..=segs {
            let u = s as f32 / segs as f32;
            let th = u * std::f32::consts::TAU;
            let n = [phi.sin() * th.sin(), phi.cos(), phi.sin() * th.cos()];
            let pos = [
                centre[0] + radii[0] * n[0],
                centre[1] + radii[1] * n[1],
                centre[2] + radii[2] * n[2],
            ];
            // Normal of an ellipsoid: scale by 1/radius, then normalise.
            let m = [n[0] / radii[0], n[1] / radii[1], n[2] / radii[2]];
            let len = (m[0] * m[0] + m[1] * m[1] + m[2] * m[2]).sqrt().max(1e-6);
            out.vertices.push([
                pos[0],
                pos[1],
                pos[2],
                m[0] / len,
                m[1] / len,
                m[2] / len,
                part,
            ]);
        }
    }
    let row = segs + 1;
    for r in 0..rings {
        for s in 0..segs {
            let a = base + r * row + s;
            let b = a + row;
            // Counter-clockwise seen from outside.
            out.indices
                .extend_from_slice(&[a, b, a + 1, a + 1, b, b + 1]);
        }
    }
}

fn torus(out: &mut Mesh, y: f32, big: f32, small: f32, segs: u16, sides: u16, part: f32) {
    let base = out.vertices.len() as u16;
    for i in 0..=segs {
        let a = i as f32 / segs as f32 * std::f32::consts::TAU;
        for j in 0..=sides {
            let b = j as f32 / sides as f32 * std::f32::consts::TAU;
            let n = [b.cos() * a.cos(), b.sin(), b.cos() * a.sin()];
            let r = big + small * b.cos();
            out.vertices.push([
                r * a.cos(),
                y + small * b.sin(),
                r * a.sin(),
                n[0],
                n[1],
                n[2],
                part,
            ]);
        }
    }
    let row = sides + 1;
    for i in 0..segs {
        for j in 0..sides {
            let a = base + i * row + j;
            let b = a + row;
            out.indices
                .extend_from_slice(&[a, a + 1, b, a + 1, b + 1, b]);
        }
    }
}

/// The mascot model, in body radii, facing +z.
pub fn mesh() -> Mesh {
    let mut m = Mesh {
        vertices: Vec::new(),
        indices: Vec::new(),
        ranges: [(0, 0); 4],
    };
    let mark = |m: &Mesh| m.indices.len();
    let s = mark(&m);
    torus(&mut m, 1.15, 0.62, 0.07, 24, 6, HALO);
    m.ranges[0] = (s, m.indices.len() - s);
    let s = mark(&m);
    ellipsoid(&mut m, [0.0, 0.0, 0.0], [1.0, 1.0, 1.0], 12, 18, BODY);
    m.ranges[1] = (s, m.indices.len() - s);
    let s = mark(&m);
    ellipsoid(&mut m, [-0.34, EYE_Y, 0.9], [0.15, 0.19, 0.08], 6, 10, EYE);
    ellipsoid(&mut m, [0.34, EYE_Y, 0.9], [0.15, 0.19, 0.08], 6, 10, EYE);
    m.ranges[2] = (s, m.indices.len() - s);
    let s = mark(&m);
    ellipsoid(
        &mut m,
        [0.0, MOUTH_Y, 0.92],
        [0.24, 0.12, 0.06],
        6,
        12,
        MOUTH,
    );
    m.ranges[3] = (s, m.indices.len() - s);
    m
}

// ---- small matrix helpers (column-major, as GL wants) ----

pub type Mat4 = [f32; 16];

pub fn mul(a: &Mat4, b: &Mat4) -> Mat4 {
    let mut out = [0.0; 16];
    for c in 0..4 {
        for r in 0..4 {
            out[c * 4 + r] = (0..4).map(|k| a[k * 4 + r] * b[c * 4 + k]).sum();
        }
    }
    out
}

fn rot_x(a: f32) -> Mat4 {
    let (s, c) = a.sin_cos();
    [
        1.0, 0.0, 0.0, 0.0, 0.0, c, s, 0.0, 0.0, -s, c, 0.0, 0.0, 0.0, 0.0, 1.0,
    ]
}
fn rot_y(a: f32) -> Mat4 {
    let (s, c) = a.sin_cos();
    [
        c, 0.0, -s, 0.0, 0.0, 1.0, 0.0, 0.0, s, 0.0, c, 0.0, 0.0, 0.0, 0.0, 1.0,
    ]
}
fn rot_z(a: f32) -> Mat4 {
    let (s, c) = a.sin_cos();
    [
        c, s, 0.0, 0.0, -s, c, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
    ]
}
fn scale(x: f32, y: f32, z: f32) -> Mat4 {
    [
        x, 0.0, 0.0, 0.0, 0.0, y, 0.0, 0.0, 0.0, 0.0, z, 0.0, 0.0, 0.0, 0.0, 1.0,
    ]
}
fn translate(x: f32, y: f32, z: f32) -> Mat4 {
    [
        1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, x, y, z, 1.0,
    ]
}
fn perspective(fov_y: f32, aspect: f32, near: f32, far: f32) -> Mat4 {
    let f = 1.0 / (fov_y / 2.0).tan();
    let nf = 1.0 / (near - far);
    [
        f / aspect,
        0.0,
        0.0,
        0.0,
        0.0,
        f,
        0.0,
        0.0,
        0.0,
        0.0,
        (far + near) * nf,
        -1.0,
        0.0,
        0.0,
        2.0 * far * near * nf,
        0.0,
    ]
}

/// `(model, model-view-projection)` for a pose, in a square viewport.
pub fn matrices(p: &Pose) -> (Mat4, Mat4) {
    let w = 1.0 / p.squash.max(0.1).sqrt();
    let model = mul(
        &translate(0.0, p.bob, 0.0),
        &mul(
            &rot_y(p.yaw),
            &mul(
                &rot_x(p.pitch),
                &mul(&rot_z(p.roll), &scale(w, p.squash, w)),
            ),
        ),
    );
    let view = translate(0.0, -0.1, -4.6);
    let proj = perspective(35f32.to_radians(), 1.0, 0.1, 20.0);
    (model, mul(&proj, &mul(&view, &model)))
}

#[cfg(feature = "glow")]
pub use gl::MascotGl;

#[cfg(feature = "glow")]
#[expect(unsafe_code)] // glow is an unsafe API
mod gl {
    use super::{Mesh, Pose, matrices, mesh};
    use eframe::egui_glow::{self, glow};
    use glow::HasContext as _;

    const VS: &str = r#"
        in vec3 a_pos;
        in vec3 a_normal;
        in float a_part;
        uniform mat4 u_mvp;
        uniform mat4 u_model;
        uniform vec2 u_eye;
        uniform float u_blink;
        uniform float u_mouth;
        uniform float u_halo_scale;
        out vec3 v_normal;
        out float v_part;
        void main() {
            vec3 p = a_pos;
            if (a_part > 0.5 && a_part < 1.5) {
                p.y = EYE_Y + (p.y - EYE_Y) * (1.0 - 0.9 * u_blink);
                p.x += u_eye.x * 0.07;
                p.y -= u_eye.y * 0.05;
            } else if (a_part > 1.5 && a_part < 2.5) {
                p.y = MOUTH_Y + (p.y - MOUTH_Y) * (0.2 + 1.6 * u_mouth);
            } else if (a_part > 2.5) {
                p.xz *= u_halo_scale;
            }
            v_normal = mat3(u_model) * a_normal;
            v_part = a_part;
            gl_Position = u_mvp * vec4(p, 1.0);
        }
    "#;

    const FS: &str = r#"
        precision mediump float;
        in vec3 v_normal;
        in float v_part;
        uniform vec3 u_color;
        uniform float u_glow;
        uniform float u_halo;
        out vec4 out_color;
        void main() {
            vec3 n = normalize(v_normal);
            float light = 0.35 + 0.65 * max(dot(n, normalize(vec3(-0.4, 0.6, 0.8))), 0.0);
            vec3 c;
            float a = 1.0;
            if (v_part < 0.5) {
                c = u_color * light + u_glow * vec3(0.35);
            } else if (v_part < 1.5) {
                c = vec3(1.0) * (0.75 + 0.25 * light);
            } else if (v_part < 2.5) {
                c = vec3(0.12, 0.08, 0.1);
            } else {
                c = mix(u_color, vec3(1.0), 0.4);
                a = u_halo;
            }
            out_color = vec4(c, a);
        }
    "#;

    /// The uploaded mesh and shader program. Create once per GL context.
    pub struct MascotGl {
        program: glow::Program,
        vao: glow::VertexArray,
        vbo: glow::Buffer,
        ebo: glow::Buffer,
        ranges: [(usize, usize); 4],
    }

    impl MascotGl {
        /// None when the GL version has no `in`/`out` shader interface (then the 2D face is used).
        pub fn new(gl: &glow::Context) -> Option<Self> {
            let version = egui_glow::ShaderVersion::get(gl);
            if !version.is_new_shader_interface() {
                return None;
            }
            let defines = format!(
                "#define EYE_Y {:.3}\n#define MOUTH_Y {:.3}\n",
                super::EYE_Y,
                super::MOUTH_Y
            );
            unsafe {
                let program = gl.create_program().ok()?;
                let mut shaders = Vec::new();
                for (kind, src) in [(glow::VERTEX_SHADER, VS), (glow::FRAGMENT_SHADER, FS)] {
                    let shader = gl.create_shader(kind).ok()?;
                    gl.shader_source(
                        shader,
                        &format!("{}\n{defines}{src}", version.version_declaration()),
                    );
                    gl.compile_shader(shader);
                    if !gl.get_shader_compile_status(shader) {
                        log::warn!("mascot shader: {}", gl.get_shader_info_log(shader));
                        return None;
                    }
                    gl.attach_shader(program, shader);
                    shaders.push(shader);
                }
                gl.bind_attrib_location(program, 0, "a_pos");
                gl.bind_attrib_location(program, 1, "a_normal");
                gl.bind_attrib_location(program, 2, "a_part");
                gl.link_program(program);
                for s in shaders {
                    gl.detach_shader(program, s);
                    gl.delete_shader(s);
                }
                if !gl.get_program_link_status(program) {
                    log::warn!("mascot program: {}", gl.get_program_info_log(program));
                    return None;
                }

                let Mesh {
                    vertices,
                    indices,
                    ranges,
                } = mesh();
                let vao = gl.create_vertex_array().ok()?;
                gl.bind_vertex_array(Some(vao));
                let vbo = gl.create_buffer().ok()?;
                gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
                let flat: Vec<f32> = vertices.iter().flatten().copied().collect();
                gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, bytes_of(&flat), glow::STATIC_DRAW);
                let ebo = gl.create_buffer().ok()?;
                gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(ebo));
                let idx: Vec<u8> = indices.iter().flat_map(|i| i.to_ne_bytes()).collect();
                gl.buffer_data_u8_slice(glow::ELEMENT_ARRAY_BUFFER, &idx, glow::STATIC_DRAW);
                let stride = 7 * 4;
                gl.enable_vertex_attrib_array(0);
                gl.vertex_attrib_pointer_f32(0, 3, glow::FLOAT, false, stride, 0);
                gl.enable_vertex_attrib_array(1);
                gl.vertex_attrib_pointer_f32(1, 3, glow::FLOAT, false, stride, 12);
                gl.enable_vertex_attrib_array(2);
                gl.vertex_attrib_pointer_f32(2, 1, glow::FLOAT, false, stride, 24);
                gl.bind_vertex_array(None);
                gl.bind_buffer(glow::ARRAY_BUFFER, None);
                Some(Self {
                    program,
                    vao,
                    vbo,
                    ebo,
                    ranges,
                })
            }
        }

        pub fn destroy(&self, gl: &glow::Context) {
            unsafe {
                gl.delete_program(self.program);
                gl.delete_vertex_array(self.vao);
                gl.delete_buffer(self.vbo);
                gl.delete_buffer(self.ebo);
            }
        }

        /// Draw into the current viewport (the paint callback's square rect).
        pub fn paint(&self, gl: &glow::Context, pose: &Pose, color: [f32; 3]) {
            let (model, mvp) = matrices(pose);
            unsafe {
                gl.use_program(Some(self.program));
                let u = |name: &str| gl.get_uniform_location(self.program, name);
                gl.uniform_matrix_4_f32_slice(u("u_mvp").as_ref(), false, &mvp);
                gl.uniform_matrix_4_f32_slice(u("u_model").as_ref(), false, &model);
                gl.uniform_2_f32(u("u_eye").as_ref(), pose.eye.x, pose.eye.y);
                gl.uniform_1_f32(u("u_blink").as_ref(), pose.blink);
                gl.uniform_1_f32(u("u_mouth").as_ref(), pose.mouth);
                gl.uniform_1_f32(u("u_halo_scale").as_ref(), pose.halo_scale);
                gl.uniform_3_f32(u("u_color").as_ref(), color[0], color[1], color[2]);
                gl.uniform_1_f32(u("u_glow").as_ref(), pose.glow);
                gl.uniform_1_f32(u("u_halo").as_ref(), pose.halo);
                gl.bind_vertex_array(Some(self.vao));
                // No depth buffer here: back faces are culled and parts drawn back to front.
                gl.enable(glow::CULL_FACE);
                gl.cull_face(glow::BACK);
                gl.front_face(glow::CCW);
                gl.enable(glow::BLEND);
                gl.blend_func(glow::SRC_ALPHA, glow::ONE_MINUS_SRC_ALPHA);
                for (i, (first, count)) in self.ranges.iter().enumerate() {
                    if i == 0 && pose.halo <= 0.01 {
                        continue;
                    }
                    if i == 0 {
                        gl.disable(glow::CULL_FACE); // the thin ring is seen from both sides
                    } else if i == 1 {
                        gl.enable(glow::CULL_FACE);
                    }
                    gl.draw_elements(
                        glow::TRIANGLES,
                        *count as i32,
                        glow::UNSIGNED_SHORT,
                        (*first * 2) as i32,
                    );
                }
                gl.disable(glow::CULL_FACE);
                gl.bind_vertex_array(None);
                gl.use_program(None);
            }
        }
    }

    fn bytes_of(v: &[f32]) -> &[u8] {
        // SAFETY: f32 has no padding and any byte pattern is a valid u8.
        unsafe { std::slice::from_raw_parts(v.as_ptr().cast::<u8>(), std::mem::size_of_val(v)) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(mode: Mode) -> Input {
        Input {
            mode,
            rms: 0.0,
            time: 1.0,
            pos: Pos2::new(100.0, 100.0),
            look_at: None,
            target: None,
        }
    }

    #[test]
    fn idle_bobs_and_blinks_now_and_then() {
        let bobs: Vec<f32> = (0..20)
            .map(|i| {
                pose(&Input {
                    time: i as f32 * 0.1,
                    ..input(Mode::Idle)
                })
                .bob
            })
            .collect();
        assert!(
            bobs.iter().any(|b| *b > 0.03) && bobs.iter().any(|b| *b < -0.03),
            "{bobs:?}"
        );
        let blinks = (0..370)
            .filter(|i| {
                pose(&Input {
                    time: *i as f32 * 0.01,
                    ..input(Mode::Idle)
                })
                .blink
                    > 0.5
            })
            .count();
        assert!(
            (5..=30).contains(&blinks),
            "{blinks} blinking frames in 3.7 s"
        );
    }

    #[test]
    fn idle_eyes_follow_the_pointer() {
        let right = pose(&Input {
            look_at: Some(Pos2::new(700.0, 100.0)),
            ..input(Mode::Idle)
        });
        assert!(right.eye.x > 0.9 && right.yaw > 0.0);
        let up = pose(&Input {
            look_at: Some(Pos2::new(100.0, 0.0)),
            ..input(Mode::Idle)
        });
        assert!(up.eye.y < 0.0 && up.eye.x.abs() < 1e-6);
    }

    #[test]
    fn listening_shows_a_pulsing_halo_and_only_then() {
        let a = pose(&Input {
            time: 0.0,
            ..input(Mode::Listening)
        });
        let b = pose(&Input {
            time: 0.26,
            ..input(Mode::Listening)
        });
        assert!(a.halo > 0.4 && b.halo > 0.4 && (a.halo_scale - b.halo_scale).abs() > 0.02);
        for m in [Mode::Idle, Mode::Thinking, Mode::Pointing] {
            assert_eq!(pose(&input(m)).halo, 0.0, "{m:?}");
        }
    }

    #[test]
    fn thinking_spins() {
        let a = pose(&Input {
            time: 0.1,
            ..input(Mode::Thinking)
        })
        .yaw;
        let b = pose(&Input {
            time: 0.5,
            ..input(Mode::Thinking)
        })
        .yaw;
        assert!((b - a).abs() > 0.5);
    }

    #[test]
    fn pointing_tilts_toward_the_target() {
        let left = pose(&Input {
            target: Some(Pos2::new(0.0, 100.0)),
            ..input(Mode::Pointing)
        });
        assert!(left.yaw < 0.0 && left.roll > 0.0 && left.eye.x < 0.0);
        let below = pose(&Input {
            target: Some(Pos2::new(100.0, 400.0)),
            ..input(Mode::Pointing)
        });
        assert!(below.pitch > 0.0);
        assert_eq!(pose(&input(Mode::Pointing)).yaw, 0.0, "no target, no tilt");
    }

    #[test]
    fn speech_opens_the_mouth_in_every_mode() {
        for m in [Mode::Idle, Mode::Listening, Mode::Thinking, Mode::Pointing] {
            let quiet = pose(&input(m));
            let loud = pose(&Input {
                rms: 0.9,
                ..input(m)
            });
            assert_eq!(quiet.mouth, 0.0);
            assert!(
                loud.mouth > 0.8 && loud.glow > 0.6 && loud.squash > 1.05,
                "{m:?}"
            );
        }
    }

    #[test]
    fn bad_numbers_give_a_still_finite_pose() {
        let p = pose(&Input {
            rms: f32::NAN,
            time: f32::INFINITY,
            pos: Pos2::new(f32::NAN, 0.0),
            look_at: Some(Pos2::new(f32::INFINITY, f32::NAN)),
            ..input(Mode::Idle)
        });
        for v in [
            p.bob,
            p.squash,
            p.yaw,
            p.pitch,
            p.roll,
            p.eye.x,
            p.eye.y,
            p.blink,
            p.mouth,
            p.glow,
            p.halo,
            p.halo_scale,
        ] {
            assert!(v.is_finite());
        }
        let (model, mvp) = matrices(&p);
        assert!(model.iter().chain(mvp.iter()).all(|v| v.is_finite()));
    }

    #[test]
    fn the_mesh_is_small_valid_and_has_every_part() {
        let m = mesh();
        let tris = m.indices.len() / 3;
        assert!(tris < 1500, "{tris} triangles");
        assert!(m.vertices.len() < u16::MAX as usize);
        assert!(m.indices.iter().all(|i| (*i as usize) < m.vertices.len()));
        for v in &m.vertices {
            let n = (v[3] * v[3] + v[4] * v[4] + v[5] * v[5]).sqrt();
            assert!((n - 1.0).abs() < 1e-3, "normal {n}");
            assert!(v.iter().all(|x| x.is_finite()));
        }
        let total: usize = m.ranges.iter().map(|r| r.1).sum();
        assert_eq!(total, m.indices.len());
        for (part, (first, count)) in [HALO, BODY, EYE, MOUTH].into_iter().zip(m.ranges) {
            assert!(count > 0);
            let i = m.indices[first] as usize;
            assert_eq!(m.vertices[i][6], part);
        }
    }

    #[test]
    fn the_face_points_at_the_camera() {
        // Eyes and mouth are in front (+z), so they are drawn over the body's front faces.
        let m = mesh();
        let (first, count) = m.ranges[2];
        let z: f32 = m.indices[first..first + count]
            .iter()
            .map(|i| m.vertices[*i as usize][2])
            .sum::<f32>()
            / count as f32;
        assert!(z > 0.8);
        let (_, mvp) = matrices(&pose(&input(Mode::Idle)));
        // The body centre projects near the middle of the viewport.
        let w = mvp[15];
        assert!((mvp[12] / w).abs() < 0.1 && (mvp[13] / w).abs() < 0.1);
    }
}
