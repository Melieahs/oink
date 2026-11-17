//! PipeWire sink exit volume control.
use super::{Endpoint, ExitVolumeStatus, Fault, Reading};
use crate::linux_devices::{self, EndpointFault};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

struct PipeWireEndpoint {
    sink_name: String,
    seen_generation: AtomicU64,
}

impl PipeWireEndpoint {
    fn map_fault(err: EndpointFault) -> Fault {
        match err {
            EndpointFault::Unsupported(_) => Fault {
                status: ExitVolumeStatus::Unsupported,
                native_code: None,
            },
            EndpointFault::Unavailable(_) => Fault {
                status: ExitVolumeStatus::Unavailable,
                native_code: None,
            },
            EndpointFault::Failed(_) => Fault {
                status: ExitVolumeStatus::BackendFailed,
                native_code: None,
            },
        }
    }
}

impl Drop for PipeWireEndpoint {
    fn drop(&mut self) {
        linux_devices::set_volume_wake(None);
    }
}

impl Endpoint for PipeWireEndpoint {
    fn changed(&self) -> bool {
        linux_devices::controls_generation() != self.seen_generation.load(Ordering::Acquire)
    }

    fn read(&mut self) -> Result<Reading, Fault> {
        let gen_now = linux_devices::controls_generation();
        let reading = linux_devices::read_endpoint(&self.sink_name).map_err(Self::map_fault)?;
        let Some(state) = reading else {
            return Err(Fault::unavailable());
        };
        self.seen_generation.store(gen_now, Ordering::Release);
        Ok(Reading {
            percent: linux_devices::ui_to_percent(state.ui_volume),
            muted: state.muted,
        })
    }

    fn write(&mut self, reading: Reading) -> Result<(), Fault> {
        linux_devices::write_endpoint(&self.sink_name, Some(reading.muted), Some(reading.percent))
            .map_err(Self::map_fault)?;
        Ok(())
    }
}

pub(super) fn open(output: &str, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Box<dyn Endpoint>, Fault> {
    let Some(sink_name) = linux_devices::strip_id(output) else {
        return Err(Fault::unavailable());
    };
    linux_devices::set_volume_wake(Some(wake));
    let mut endpoint = PipeWireEndpoint {
        sink_name: sink_name.to_owned(),
        seen_generation: AtomicU64::new(0),
    };
    if let Err(fault) = endpoint.read() {
        return Err(fault);
    }
    Ok(Box::new(endpoint))
}
