// SPDX-License-Identifier: GPL-3.0-only

use smithay::output::Output;
use tracing::warn;

use crate::{
    backend::virtual_output::{VirtualMode, position_right_of_existing},
    state::{BackendData, State},
    wayland::protocols::virtual_output::{
        VirtualOutputHandler, VirtualOutputManagerState, delegate_virtual_output,
    },
};

impl VirtualOutputHandler for State {
    fn virtual_output_state(&mut self) -> &mut VirtualOutputManagerState {
        &mut self.common.virtual_output_state
    }

    fn create_virtual_output(
        &mut self,
        name_hint: Option<&str>,
        width: i32,
        height: i32,
        refresh_mhz: i32,
    ) -> Option<Output> {
        // Validated by the protocol already; checked again here so no caller can
        // reach the backend with a mode it would refuse.
        let Some(spec) = VirtualMode::new_checked(width, height, refresh_mhz) else {
            warn!(width, height, refresh_mhz, "Refusing an out-of-range mode");
            return None;
        };
        // Unlike the startup path, nothing re-lays the outputs out afterwards, so
        // the position is decided here: beside the rightmost output rather than on
        // top of it.
        let position = position_right_of_existing(&self.common);

        let result = if matches!(self.backend, BackendData::Kms(_)) {
            self.backend
                .kms()
                .create_virtual_output(&mut self.common, spec, name_hint, position)
        } else if matches!(self.backend, BackendData::Winit(_)) {
            self.backend
                .winit()
                .create_virtual_output(&mut self.common, spec, name_hint, position)
        } else {
            warn!("Virtual outputs are not supported by this backend");
            return None;
        };

        match result {
            Ok(output) => Some(output),
            Err(err) => {
                warn!(?err, "Failed to create a virtual output for a client");
                None
            }
        }
    }

    fn destroy_virtual_output(&mut self, output: &Output) {
        let removed = if matches!(self.backend, BackendData::Kms(_)) {
            self.backend
                .kms()
                .destroy_virtual_output(&mut self.common, output)
        } else if matches!(self.backend, BackendData::Winit(_)) {
            self.backend
                .winit()
                .destroy_virtual_output(&mut self.common, output)
        } else {
            false
        };

        if !removed {
            warn!(
                "Virtual output {} was already gone when its client released it",
                output.name()
            );
        }
    }
}

delegate_virtual_output!(State);
