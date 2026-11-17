//! PipeWire microphone source capture, virtual microphone loopback, and demand monitor.
use super::{CaptureInfo, Demand, InputCandidate, InputDevice, Permission, StartPermit, VirtualOutput, permission};
use crate::linux::PipeWireCaptureStream;
use crate::linux_devices::{self, VIRTUAL_MIC_FEED_NODE, VIRTUAL_MIC_INPUT_NODE};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

pub fn inputs() -> Result<Vec<InputDevice>, String> {
    Ok(linux_devices::list_sources()?
        .into_iter()
        .map(|s| InputDevice { id: s.id, name: s.name })
        .collect())
}

pub fn default_input() -> Result<Option<InputDevice>, String> {
    Ok(linux_devices::default_source()?.map(|(id, name)| InputDevice { id, name }))
}

pub fn input_candidates() -> Result<Vec<InputCandidate>, String> {
    Ok(linux_devices::list_sources()?
        .into_iter()
        .map(|s| InputCandidate {
            input: InputDevice { id: s.id, name: s.name },
            physical: s.physical,
            built_in: s.built_in,
            forwarding_loopback: s.forwarding_loopback,
        })
        .collect())
}

pub fn virtual_output() -> Result<VirtualOutput, String> {
    if let Err(err) = linux_devices::ensure_virtual_mic() {
        tracing::warn!(%err, "PipeWire virtual microphone setup unavailable");
        return Ok(VirtualOutput::Missing);
    }
    let (_, _, feed_ready, input_ready) = linux_devices::virtual_mic_demand();
    if feed_ready && input_ready {
        Ok(VirtualOutput::Ready {
            render_id: linux_devices::encode_id(VIRTUAL_MIC_FEED_NODE),
            recording_name: "Oink Microphone".into(),
        })
    } else {
        Ok(VirtualOutput::Missing)
    }
}

pub fn switch_default_input(expected: &str, replacement: &str) -> Result<(), String> {
    let candidates = input_candidates()?;
    if !candidates
        .iter()
        .any(|c| c.input.id == replacement && c.physical && !c.forwarding_loopback && !c.input.is_forwarding_loopback())
    {
        return Err("replacement hardware microphone is unavailable".into());
    }
    let expected_raw = linux_devices::strip_source_id(expected).ok_or("invalid PipeWire source ID")?;
    let replacement_raw = linux_devices::strip_source_id(replacement).ok_or("invalid PipeWire source ID")?;
    linux_devices::set_default_source(expected_raw, replacement_raw)
}

#[derive(Debug)]
pub struct DemandMonitor {
    epoch: Arc<AtomicU64>,
    last_native_epoch: u64,
}

impl DemandMonitor {
    pub fn new() -> Result<Self, String> {
        Self::with_wake(Arc::new(|| {}))
    }

    pub fn with_wake(wake: Arc<dyn Fn() + Send + Sync>) -> Result<Self, String> {
        linux_devices::ensure_virtual_mic()?;
        let epoch = Arc::new(AtomicU64::new(1));
        let wake_epoch = Arc::clone(&epoch);
        linux_devices::set_demand_wake(Some(Arc::new(move || {
            wake_epoch.fetch_add(1, Ordering::AcqRel);
            wake();
        })));
        let (_, native_epoch, _, _) = linux_devices::virtual_mic_demand();
        Ok(Self {
            epoch,
            last_native_epoch: native_epoch,
        })
    }

    pub fn revision(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    pub fn sample(&mut self) -> Demand {
        let (active, native_epoch, feed_ready, input_ready) = linux_devices::virtual_mic_demand();
        if native_epoch != self.last_native_epoch {
            self.last_native_epoch = native_epoch;
            self.epoch.fetch_add(1, Ordering::AcqRel);
        }
        if !feed_ready || !input_ready {
            return Demand {
                active: false,
                epoch: self.epoch.load(Ordering::Acquire),
                error: Some("Oink Microphone virtual PipeWire device is not loaded".into()),
            };
        }
        Demand {
            active,
            epoch: self.epoch.load(Ordering::Acquire),
            error: None,
        }
    }
}

impl Drop for DemandMonitor {
    fn drop(&mut self) {
        linux_devices::set_demand_wake(None);
    }
}

pub struct Capture {
    stream: PipeWireCaptureStream,
    info: CaptureInfo,
}

impl std::fmt::Debug for Capture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MicrophoneCapture")
            .field("info", &self.info)
            .finish_non_exhaustive()
    }
}

impl Capture {
    pub fn start(id: &str, permit: StartPermit, encoder: crate::source::Encoder) -> Result<Self, String> {
        permit.check()?;
        match permission() {
            Permission::Granted | Permission::SystemControlled => (),
            state => {
                return Err(format!(
                    "microphone permission is {state:?}; authorization requires user action"
                ));
            }
        }
        let raw_name = linux_devices::strip_source_id(id).ok_or("selected microphone is unavailable")?;
        let candidate = input_candidates()?
            .into_iter()
            .find(|c| c.input.id == id)
            .ok_or("selected microphone is unavailable")?;
        if candidate.forwarding_loopback
            || candidate.input.is_forwarding_loopback()
            || raw_name == VIRTUAL_MIC_INPUT_NODE
        {
            return Err("select a hardware microphone, not a forwarding loopback device".into());
        }

        let source_meta = linux_devices::list_sources()?
            .into_iter()
            .find(|s| s.id == id)
            .ok_or("selected microphone is unavailable")?;

        let stream = PipeWireCaptureStream::start(raw_name, false, 512, encoder)?;
        let info = CaptureInfo {
            device: candidate.input,
            backend: "pipewire_source",
            hardware_sample_rate: source_meta.sample_rate,
            hardware_channels: source_meta.channels,
            resampler_delay_frames: 0,
        };
        Ok(Self { stream, info })
    }

    pub fn info(&self) -> &CaptureInfo {
        &self.info
    }

    pub fn error(&self) -> Option<String> {
        self.stream.error()
    }

    pub fn device_invalidated(&self) -> bool {
        self.stream.device_invalidated()
    }

    pub fn stop_after_device_invalidation(&mut self) {
        self.stream.mark_invalidated();
        self.stop();
    }

    pub fn stop(&mut self) {
        self.stream.stop();
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::channel;

    #[test]
    fn pipewire_microphone_inputs_virtual_mic_and_capture_smoke() {
        let Ok(candidates) = input_candidates() else {
            return;
        };
        if candidates.is_empty() {
            return;
        }
        assert!(candidates.iter().all(|c| c.input.id.starts_with(linux_devices::SOURCE_ID_PREFIX)));

        if let Ok(VirtualOutput::Ready { render_id, recording_name }) = virtual_output() {
            assert_eq!(recording_name, "Oink Microphone");
            assert!(render_id.starts_with(linux_devices::ID_PREFIX));

            let mut monitor = DemandMonitor::new().expect("demand monitor");
            let demand = monitor.sample();
            assert_eq!(demand.error, None);

            // Feed virtual sink briefly to verify playback into `Oink Microphone Feed` succeeds.
            let sink = crate::sink::Sink::start(&render_id).expect("open virtual mic feed sink");
            std::thread::sleep(std::time::Duration::from_millis(80));
            assert_eq!(sink.error(), None);
            drop(sink);
        }

        if let Some(hw) = candidates.iter().find(|c| c.physical && !c.forwarding_loopback) {
            use std::sync::atomic::AtomicU64;
            let (encoder, mut encoded) = channel(crate::dsp::Config::low_latency_opus(), 100, false).expect("encoder");
            let permit = StartPermit {
                user_enabled: true,
                receiver_has_consumer: true,
                audible: true,
            };
            let captured_pkts = Arc::new(AtomicU64::new(0));
            let prev_ord = Arc::new(AtomicU64::new(0));
            let ord_gaps = Arc::new(AtomicU64::new(0));
            let w_pkts = Arc::clone(&captured_pkts);
            let w_prev_ord = Arc::clone(&prev_ord);
            let w_gaps = Arc::clone(&ord_gaps);
            encoded.set_packet_writer(Arc::new(move |pkt| {
                if !pkt.sleep {
                    let prev = w_prev_ord.swap(pkt.ordinal, Ordering::Relaxed);
                    if prev != 0 && pkt.ordinal != prev + 1 {
                        w_gaps.fetch_add(1, Ordering::Relaxed);
                    }
                    w_pkts.fetch_add(1, Ordering::Relaxed);
                }
                true
            }));
            let mut capture = Capture::start(&hw.input.id, permit, encoder).expect("start PipeWire mic capture");
            std::thread::sleep(std::time::Duration::from_millis(200));
            let mut discarded_total = 0usize;
            while let Some(obs) = encoded.observation() {
                discarded_total += obs.discarded_samples;
            }
            assert_eq!(capture.error(), None);
            assert!(!capture.device_invalidated());
            assert_eq!(discarded_total, 0);
            assert_eq!(ord_gaps.load(Ordering::Relaxed), 0);
            assert!(captured_pkts.load(Ordering::Relaxed) > 0);
            capture.stop();
        }
    }
}
