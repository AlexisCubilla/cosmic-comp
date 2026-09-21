// SPDX-License-Identifier: GPL-3.0-only

//! Software-only virtual output for the winit (nested/development) backend.
//!
//! Prototype gated behind `COSMIC_VIRTUAL_OUTPUT=<width>x<height>@<refresh_hz>`
//! (e.g. `COSMIC_VIRTUAL_OUTPUT=1920x1080@60`). When the variable is unset or
//! invalid, this module does nothing and the backend behaves exactly as before.
//!
//! Design notes (see `docs/virtual-output-design.md` in the outer project):
//! - The virtual output owns a plain `smithay::output::Output` with no DRM
//!   connector behind it, mirroring how `WINIT-0` already works.
//! - Frames are rendered offscreen into a persistent `GlesRenderbuffer` with the
//!   same `render::render_output` used by every backend, then discarded. A later
//!   capture transport can hook into this exact spot.
//! - Frame timing comes from a single-shot calloop `Timer` armed on demand
//!   (compositor `schedule_render` calls) and re-armed only while the previous
//!   frame produced damage. An idle compositor pays nothing: no busy loop.
//! - No persistence, no UI, no networking. Exactly one virtual output.

use std::{
    cell::RefCell,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use cosmic_comp_config::output::comp::OutputConfig;
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Bind, BufferType, ContextId, Offscreen, Renderer, buffer_dimensions, buffer_type,
            damage::{OutputDamageTracker, RenderOutputResult},
            gles::{GlesRenderbuffer, GlesTexture},
        },
    },
    desktop::layer_map_for_output,
    output::{Mode, Output, PhysicalProperties, Scale, Subpixel},
    reexports::{
        calloop::{
            LoopHandle, RegistrationToken,
            timer::{TimeoutAction, Timer},
        },
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
    },
    utils::Transform,
    wayland::{image_copy_capture::CaptureFailureReason, presentation::Refresh},
};
use tracing::{debug, error, info, warn};

use crate::{
    backend::{
        render,
        render::{CursorMode, element::AsGlowRenderer},
        winit::WinitState,
    },
    state::State,
    wayland::handlers::image_copy_capture::{FrameHolder, submit_buffer},
};

/// Environment variable gating the prototype. Unset/invalid => no virtual output.
pub const VIRTUAL_OUTPUT_ENV: &str = "COSMIC_VIRTUAL_OUTPUT";
const VIRTUAL_OUTPUT_NAME: &str = "Virtual-1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualMode {
    pub width: i32,
    pub height: i32,
    pub refresh_mhz: i32,
}

impl VirtualMode {
    pub fn interval(&self) -> Duration {
        Duration::from_secs_f64(1000.0 / self.refresh_mhz as f64)
    }
}

/// Parse `<width>x<height>[@<refresh_hz>]`, e.g. `1920x1080@60`. Refresh defaults to 60 Hz.
pub fn parse_virtual_output_spec(spec: &str) -> Option<VirtualMode> {
    let (dims, refresh_hz): (&str, i32) = match spec.trim().split_once('@') {
        Some((dims, refresh)) => (dims, refresh.trim().parse().ok()?),
        None => (spec.trim(), 60),
    };
    let (width, height) = dims.split_once('x')?;
    let width: i32 = width.trim().parse().ok()?;
    let height: i32 = height.trim().parse().ok()?;
    if !(320..=7680).contains(&width) || !(200..=4320).contains(&height) {
        return None;
    }
    if !(30..=240).contains(&refresh_hz) {
        return None;
    }
    Some(VirtualMode {
        width,
        height,
        refresh_mhz: refresh_hz * 1000,
    })
}

pub struct VirtualOutputState {
    pub output: Output,
    damage_tracker: OutputDamageTracker,
    /// Persistent offscreen target, re-allocated on size/context change.
    /// Same pattern as screencopy `SessionUserData::offscreen`.
    framebuffer: Option<(ContextId<GlesTexture>, GlesRenderbuffer)>,
    timer_token: Option<RegistrationToken>,
    loop_handle: LoopHandle<'static, State>,
    interval: Duration,
}

// Manual `Debug`: `LoopHandle<State>` is not `Debug` because `State` is not.
impl std::fmt::Debug for VirtualOutputState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VirtualOutputState")
            .field("output", &self.output.name())
            .field("interval", &self.interval)
            .field("timer_armed", &self.timer_token.is_some())
            .finish()
    }
}

impl WinitState {
    /// Create the virtual output if `COSMIC_VIRTUAL_OUTPUT` is set. Must be called
    /// after the winit backend (and its output) is fully initialized. No-op otherwise.
    pub fn maybe_create_virtual_output(&mut self, common: &mut crate::state::Common) -> Result<()> {
        let spec = match std::env::var(VIRTUAL_OUTPUT_ENV) {
            Ok(spec) => spec,
            Err(_) => {
                debug!("No {VIRTUAL_OUTPUT_ENV} set, skipping virtual output");
                return Ok(());
            }
        };
        let Some(mode) = parse_virtual_output_spec(&spec) else {
            warn!(
                "Ignoring invalid {VIRTUAL_OUTPUT_ENV}={spec:?}, expected <width>x<height>[@<refresh_hz>]"
            );
            return Ok(());
        };
        if self.virtual_output.is_some() {
            warn!("Virtual output already exists, ignoring duplicate create");
            return Ok(());
        }

        // Position right of the winit window output.
        let anchor_loc = self.output.current_location();
        let anchor_w = self.output.current_mode().map(|m| m.size.w).unwrap_or(800);
        let position = (anchor_loc.x + anchor_w, anchor_loc.y);

        let output = Output::new(
            VIRTUAL_OUTPUT_NAME.to_string(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "COSMIC".to_string(),
                model: VIRTUAL_OUTPUT_NAME.to_string(),
                serial_number: "software".to_string(),
            },
        );
        let smithay_mode = Mode {
            size: (mode.width, mode.height).into(),
            refresh: mode.refresh_mhz,
        };
        output.add_mode(smithay_mode);
        output.set_preferred(smithay_mode);
        output.change_current_state(
            Some(smithay_mode),
            Some(Transform::Normal),
            Some(Scale::Fractional(1.0)),
            Some(position.into()),
        );
        // `OutputConfig::default()` is enabled at scale 1.0, so the output joins
        // workspaces through the normal `apply_config_for_outputs` path.
        output.user_data().insert_if_missing(|| {
            RefCell::new(OutputConfig {
                mode: ((mode.width, mode.height), None),
                position: (position.0 as u32, position.1 as u32),
                ..Default::default()
            })
        });

        let damage_tracker = OutputDamageTracker::from_output(&output);
        info!(
            "Creating virtual output {} ({}x{}@{}Hz at {:?})",
            VIRTUAL_OUTPUT_NAME,
            mode.width,
            mode.height,
            mode.refresh_mhz / 1000,
            position,
        );

        common
            .output_configuration_state
            .add_heads(std::iter::once(&output));
        common.add_output(&output);
        layer_map_for_output(&output).arrange();

        self.virtual_output = Some(VirtualOutputState {
            output,
            damage_tracker,
            framebuffer: None,
            timer_token: None,
            // `Common` already owns a `'static` handle; cloning it avoids tying
            // our timer to the `&mut EventLoop` borrow of backend init.
            loop_handle: common.event_loop_handle.clone(),
            interval: mode.interval(),
        });
        // Kick the first frame; the timer chain sustains itself while damage flows.
        let output = self.virtual_output.as_ref().unwrap().output.clone();
        self.schedule_virtual_render(&output);
        Ok(())
    }

    /// Tear down the virtual output: stop its frame timer, unadvertise it and
    /// migrate its workspaces/windows through the normal removal path.
    /// Safe to call when no virtual output exists.
    pub fn destroy_virtual_output(&mut self, common: &mut crate::state::Common) {
        let Some(virtual_output) = self.virtual_output.take() else {
            return;
        };
        if let Some(token) = virtual_output.timer_token {
            virtual_output.loop_handle.remove(token);
        }
        info!("Destroying virtual output {}", VIRTUAL_OUTPUT_NAME);
        common
            .output_configuration_state
            .remove_heads(std::iter::once(&virtual_output.output));
        common.remove_output(&virtual_output.output);
        // `framebuffer` and `damage_tracker` drop here; no Wayland objects leak
        // because removal above withdraws the `wl_output` global and migrates content.
    }

    /// Arm a single-shot frame timer if none is pending. Called on compositor
    /// render demand for the virtual output; cheap no-op otherwise.
    pub fn schedule_virtual_render(&mut self, output: &Output) {
        let Some(virtual_output) = self.virtual_output.as_mut() else {
            return;
        };
        if virtual_output.output != *output || virtual_output.timer_token.is_some() {
            return;
        }
        let interval = virtual_output.interval;
        let token = virtual_output.loop_handle.insert_source(
            Timer::from_duration(interval),
            move |_, _, state: &mut State| {
                let winit = state.backend.winit();
                if let Some(virtual_output) = winit.virtual_output.as_mut() {
                    // Single-shot source removes itself; clear the token first so a
                    // render below may arm the next frame.
                    virtual_output.timer_token = None;
                }
                if let Err(err) = state
                    .backend
                    .winit()
                    .render_virtual_output(&mut state.common)
                {
                    error!(?err, "Failed to render virtual output frame.");
                }
                TimeoutAction::Drop
            },
        );
        match token {
            Ok(token) => virtual_output.timer_token = Some(token),
            Err(err) => warn!(?err, "Failed to arm virtual output frame timer"),
        }
    }

    /// Render one frame offscreen and discard it. Frame callbacks and presentation
    /// feedback still flow, so clients throttle against the virtual refresh rate.
    /// Re-arms the timer only when the frame produced damage.
    pub fn render_virtual_output(&mut self, common: &mut crate::state::Common) -> Result<()> {
        let (renderer, virtual_output, screen_filter) = (
            self.backend.renderer(),
            self.virtual_output.as_mut().context("no virtual output")?,
            &mut self.screen_filter_state,
        );
        let output = virtual_output.output.clone();
        let mode = output
            .current_mode()
            .context("virtual output has no mode")?;
        let buffer_size = mode.size.to_logical(1).to_buffer(1, Transform::Normal);

        // Reuse one renderbuffer across frames; re-allocate on size/context change
        // (same pattern as screencopy sessions). Buffer age follows the same rule:
        // 0 on (re)allocation (full redraw), otherwise 1, because consecutive
        // renders into our own persistent buffer are exactly one frame apart.
        // A constant age of 0 would report full damage on *every* render and turn
        // the on-demand timer into a 60 Hz busy loop, so never do that.
        let context_id = renderer.glow_renderer().context_id();
        let reallocate = virtual_output
            .framebuffer
            .as_ref()
            .is_none_or(|(id, rb)| *id != context_id || rb.size() != buffer_size);
        if reallocate {
            debug!("(Re)allocating virtual output framebuffer ({buffer_size:?})");
            let rb = Offscreen::<GlesRenderbuffer>::create_buffer(
                renderer,
                Fourcc::Abgr8888,
                buffer_size,
            )?;
            virtual_output.framebuffer = Some((context_id, rb));
        }
        let (_, rb) = virtual_output.framebuffer.as_mut().unwrap();
        let mut fb = renderer.bind(rb).context("bind virtual framebuffer")?;

        let result = render::render_output(
            None,
            &mut *renderer,
            &mut fb,
            &mut virtual_output.damage_tracker,
            if reallocate { 0 } else { 1 },
            &common.shell,
            common.clock.now(),
            &output,
            CursorMode::NotDefault,
            screen_filter,
            &common.event_loop_handle,
        );
        let RenderOutputResult {
            damage,
            states,
            sync,
        } = result?;
        std::mem::drop(fb);

        common.send_frames(&output, None);
        common.update_primary_output(&output, &states);
        common.send_dmabuf_feedback(&output, &states, |_| None);
        let had_damage = damage.is_some();
        if had_damage {
            let mut output_presentation_feedback = common
                .shell
                .read()
                .take_presentation_feedback(&output, &states);
            output_presentation_feedback.presented(
                common.clock.now(),
                output
                    .current_mode()
                    .map(|mode| {
                        Refresh::Fixed(Duration::from_secs_f64(1000.0 / mode.refresh as f64))
                    })
                    .unwrap_or(Refresh::Unknown),
                0,
                wp_presentation_feedback::Kind::Vsync,
            );
        }
        std::mem::drop(states);

        // Serve pending image-copy-capture frames by blitting the just-rendered
        // offscreen buffer into the client's SHM buffer. The output has a fixed
        // size, so a mismatched client buffer is simply failed (no constraint
        // tracking needed); dmabuf clients are failed too until direct rendering
        // into client buffers is implemented (needs per-output element gathering).
        let transform = output.current_transform();
        let expected_size = mode.size.to_logical(1).to_buffer(1, Transform::Normal);
        for (_session, frame) in output.take_pending_frames() {
            let buffer = frame.buffer();
            if buffer_dimensions(&buffer) != Some(expected_size) {
                frame.fail(CaptureFailureReason::BufferConstraints);
                continue;
            }
            if !matches!(buffer_type(&buffer), Some(BufferType::Shm)) {
                warn!("Virtual output capture only supports SHM buffers for now");
                frame.fail(CaptureFailureReason::Unknown);
                continue;
            }
            // Re-bind our persistent renderbuffer as the blit source. The copy
            // below is synchronous (memcpy before return), so no referenced
            // buffers need to be retained.
            let mut src = renderer.bind(rb).context("bind virtual capture source")?;
            match submit_buffer(
                frame,
                &mut *renderer,
                Some(&mut src),
                transform,
                damage.map(|v| v.as_slice()),
                sync.clone(),
                Vec::new(),
            ) {
                Ok(Some(data)) => data.send_success_when_ready(
                    transform,
                    &common.event_loop_handle,
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or(Duration::ZERO),
                ),
                Ok(None) => {} // success already sent (no damage: client keeps its frame),
                Err(err) => warn!(?err, "Virtual output capture blit failed"),
            }
        }
        std::mem::drop(sync);
        // NOTE: `damage` (Option<&Vec>) is `Copy`, so an explicit drop would be a
        // no-op; NLL ends its borrow here since it is not used below.

        if had_damage {
            // Content is still changing (video, animation, cursor): keep the clock running.
            self.schedule_virtual_render(&output);
        } else {
            // Parked: logged at DEBUG (not TRACE) because upstream pins tracing
            // `max_level_debug`, which statically compiles out `trace!` call sites.
            // This fires once per idle transition, never per frame.
            debug!("virtual output frame had no damage, timer parked");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_full_spec() {
        assert_eq!(
            parse_virtual_output_spec("1920x1080@60"),
            Some(VirtualMode {
                width: 1920,
                height: 1080,
                refresh_mhz: 60_000,
            })
        );
    }

    #[test]
    fn refresh_defaults_to_60() {
        assert_eq!(
            parse_virtual_output_spec("2560x1440"),
            Some(VirtualMode {
                width: 2560,
                height: 1440,
                refresh_mhz: 60_000,
            })
        );
    }

    #[test]
    fn rejects_garbage() {
        for spec in [
            "",
            "foo",
            "1920",
            "1920x",
            "x1080@60",
            "1920x1080@0",
            "1920x1080@1000",
            "0x0",
            "100x100@60",
            "1920x1080@-1",
            "1920x1080x60",
        ] {
            assert_eq!(parse_virtual_output_spec(spec), None, "{spec:?}");
        }
    }

    #[test]
    fn interval_math() {
        let mode = VirtualMode {
            width: 1920,
            height: 1080,
            refresh_mhz: 60_000,
        };
        let secs = mode.interval().as_secs_f64();
        assert!((secs - 1.0 / 60.0).abs() < 1e-9, "{secs}");
    }
}
