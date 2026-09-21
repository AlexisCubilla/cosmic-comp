// SPDX-License-Identifier: GPL-3.0-only

//! Runtime creation of software-only outputs.
//!
//! Every other major Wayland compositor exposes this over IPC — `swaymsg
//! create_output`, `hyprctl output create headless`, Mutter's
//! `CreateVirtualMonitor`, KWin's `stream_virtual_output` — and none of them
//! requires restarting the session. This is the COSMIC equivalent.
//!
//! Lifetime follows KWin and Mutter rather than sway and Hyprland: the output
//! belongs to the object that created it and disappears with it, so a remote
//! display sink that crashes cannot leave a display behind that nobody can see.
//! Outputs that must survive a restart are a separate, compositor-owned concern.

mod generated {
    use smithay::reexports::wayland_server::{self};

    pub mod __interfaces {
        use wayland_backend;
        wayland_scanner::generate_interfaces!(
            "resources/protocols/cosmic-virtual-output-unstable-v1.xml"
        );
    }
    use self::__interfaces::*;

    wayland_scanner::generate_server_code!(
        "resources/protocols/cosmic-virtual-output-unstable-v1.xml"
    );
}

pub use generated::zcosmic_virtual_output_v1::FailureReason;
use generated::{zcosmic_virtual_output_manager_v1, zcosmic_virtual_output_v1};
pub use generated::{
    zcosmic_virtual_output_manager_v1::ZcosmicVirtualOutputManagerV1,
    zcosmic_virtual_output_v1::ZcosmicVirtualOutputV1,
};

use smithay::{
    output::{Output, WeakOutput},
    reexports::wayland_server::{
        Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
        backend::{ClientId, GlobalId},
    },
};
use std::sync::Mutex;

/// Bounds for a requested mode. Generous on purpose: the compositor only needs
/// to reject values that cannot describe a usable output.
const MIN_DIMENSION: i32 = 1;
const MAX_DIMENSION: i32 = 16384;
const MIN_REFRESH_MHZ: i32 = 1_000;
const MAX_REFRESH_MHZ: i32 = 1_000_000;

pub trait VirtualOutputHandler {
    fn virtual_output_state(&mut self) -> &mut VirtualOutputManagerState;

    /// Create a software-only output, or `None` when the backend cannot.
    /// `name_hint` is empty when the client did not ask for a specific name.
    fn create_virtual_output(
        &mut self,
        name_hint: Option<&str>,
        width: i32,
        height: i32,
        refresh_mhz: i32,
    ) -> Option<Output>;

    /// Remove an output created through this protocol. Called when the client
    /// destroys the object and when it disconnects.
    fn destroy_virtual_output(&mut self, output: &Output);
}

#[derive(Debug)]
pub struct VirtualOutputManagerState {
    global: GlobalId,
}

impl VirtualOutputManagerState {
    pub fn new<D, F>(dh: &DisplayHandle, client_filter: F) -> VirtualOutputManagerState
    where
        D: GlobalDispatch<ZcosmicVirtualOutputManagerV1, VirtualOutputGlobalData> + 'static,
        F: for<'a> Fn(&'a Client) -> bool + Clone + Send + Sync + 'static,
    {
        let global = dh.create_global::<D, ZcosmicVirtualOutputManagerV1, _>(
            1,
            VirtualOutputGlobalData {
                filter: Box::new(client_filter),
            },
        );
        VirtualOutputManagerState { global }
    }

    pub fn global_id(&self) -> GlobalId {
        self.global.clone()
    }
}

pub struct VirtualOutputGlobalData {
    filter: Box<dyn for<'a> Fn(&'a Client) -> bool + Send + Sync>,
}

/// The output this object owns, if creation succeeded.
#[derive(Default)]
pub struct VirtualOutputData {
    output: Mutex<Option<WeakOutput>>,
}

impl<D> GlobalDispatch<ZcosmicVirtualOutputManagerV1, VirtualOutputGlobalData, D>
    for VirtualOutputManagerState
where
    D: GlobalDispatch<ZcosmicVirtualOutputManagerV1, VirtualOutputGlobalData>
        + Dispatch<ZcosmicVirtualOutputManagerV1, ()>
        + 'static,
{
    fn bind(
        _state: &mut D,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<ZcosmicVirtualOutputManagerV1>,
        _global_data: &VirtualOutputGlobalData,
        data_init: &mut DataInit<'_, D>,
    ) {
        data_init.init(resource, ());
    }

    fn can_view(client: Client, global_data: &VirtualOutputGlobalData) -> bool {
        (global_data.filter)(&client)
    }
}

impl<D> Dispatch<ZcosmicVirtualOutputManagerV1, (), D> for VirtualOutputManagerState
where
    D: GlobalDispatch<ZcosmicVirtualOutputManagerV1, VirtualOutputGlobalData>
        + Dispatch<ZcosmicVirtualOutputManagerV1, ()>
        + Dispatch<ZcosmicVirtualOutputV1, VirtualOutputData>
        + VirtualOutputHandler
        + 'static,
{
    fn request(
        state: &mut D,
        _client: &Client,
        _obj: &ZcosmicVirtualOutputManagerV1,
        request: zcosmic_virtual_output_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            zcosmic_virtual_output_manager_v1::Request::CreateOutput {
                id,
                name,
                width,
                height,
                refresh,
            } => {
                let obj = data_init.init(id, VirtualOutputData::default());

                if !(MIN_DIMENSION..=MAX_DIMENSION).contains(&width)
                    || !(MIN_DIMENSION..=MAX_DIMENSION).contains(&height)
                    || !(MIN_REFRESH_MHZ..=MAX_REFRESH_MHZ).contains(&refresh)
                {
                    obj.failed(FailureReason::InvalidMode);
                    return;
                }

                let name_hint = (!name.is_empty()).then_some(name.as_str());
                match state.create_virtual_output(name_hint, width, height, refresh) {
                    Some(output) => {
                        *obj.data::<VirtualOutputData>()
                            .unwrap()
                            .output
                            .lock()
                            .unwrap() = Some(output.downgrade());
                        obj.created(output.name());
                    }
                    None => obj.failed(FailureReason::Allocation),
                }
            }
            zcosmic_virtual_output_manager_v1::Request::Destroy => {}
        }
    }
}

impl<D> Dispatch<ZcosmicVirtualOutputV1, VirtualOutputData, D> for VirtualOutputManagerState
where
    D: Dispatch<ZcosmicVirtualOutputV1, VirtualOutputData> + VirtualOutputHandler + 'static,
{
    fn request(
        _state: &mut D,
        _client: &Client,
        _obj: &ZcosmicVirtualOutputV1,
        request: zcosmic_virtual_output_v1::Request,
        _data: &VirtualOutputData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            // Removal happens in `destroyed`, which also covers a client that
            // disconnects without destroying the object.
            zcosmic_virtual_output_v1::Request::Destroy => {}
        }
    }

    fn destroyed(
        state: &mut D,
        _client: ClientId,
        _obj: &ZcosmicVirtualOutputV1,
        data: &VirtualOutputData,
    ) {
        let output = data.output.lock().unwrap().take();
        if let Some(output) = output.as_ref().and_then(|weak| weak.upgrade()) {
            state.destroy_virtual_output(&output);
        }
    }
}

macro_rules! delegate_virtual_output {
    ($(@<$( $lt:tt $( : $clt:tt $(+ $dlt:tt )* )? ),+>)? $ty: ty) => {
        smithay::reexports::wayland_server::delegate_global_dispatch!($(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
            $crate::wayland::protocols::virtual_output::ZcosmicVirtualOutputManagerV1: $crate::wayland::protocols::virtual_output::VirtualOutputGlobalData
        ] => $crate::wayland::protocols::virtual_output::VirtualOutputManagerState);
        smithay::reexports::wayland_server::delegate_dispatch!($(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
            $crate::wayland::protocols::virtual_output::ZcosmicVirtualOutputManagerV1: ()
        ] => $crate::wayland::protocols::virtual_output::VirtualOutputManagerState);
        smithay::reexports::wayland_server::delegate_dispatch!($(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
            $crate::wayland::protocols::virtual_output::ZcosmicVirtualOutputV1: $crate::wayland::protocols::virtual_output::VirtualOutputData
        ] => $crate::wayland::protocols::virtual_output::VirtualOutputManagerState);
    };
}
pub(crate) use delegate_virtual_output;
