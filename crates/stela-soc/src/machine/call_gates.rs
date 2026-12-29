//! The StelaGPU call gates' placement on the board: one for each GPU.

use super::*;
use alloc::sync::Arc;

impl AppleDevices {
    /// Mount the copy-only Reims windows for a hosted ARM64 guest.
    pub fn add_hosted_reims(
        &mut self,
        addresses: stela_contracts::reims_hosted::Apertures,
        transport: impl stela_contracts::reims_hosted::Transport + 'static,
    ) -> Result<DeviceId, stela_contracts::reims_hosted::InstallError> {
        stela_contracts::reims_hosted::install(&mut self.bus, addresses, transport)
    }

    /// Connect the transport's completion notification to a guest AIC vector.
    pub fn add_hosted_reims_with_interrupt(
        &mut self,
        addresses: stela_contracts::reims_hosted::Apertures,
        transport: impl stela_contracts::reims_hosted::Transport + 'static,
        vector: u32,
    ) -> Result<DeviceId, stela_contracts::reims_hosted::InstallError> {
        use stela_contracts::reims_hosted::{self, InstallError};
        let Some(Controller::V2(id)) = self.aic else {
            return Err(InstallError::InterruptInput);
        };
        let input = self.bus.device::<Aic2>(id)
            .and_then(|aic| aic.input_for_vector(vector))
            .ok_or(InstallError::InterruptInput)?;
        let metrics = Arc::new(reims_hosted::IrqMetrics::new());
        let id = reims_hosted::install_with_interrupt_metrics(
            &mut self.bus,
            addresses,
            transport,
            input,
            Arc::clone(&metrics),
        )?;
        self.hosted_reims_metrics = Some(metrics);
        Ok(id)
    }

    /// Mount only registers and doorbells on the MMIO bus when BAR2 is mapped
    /// directly in guest physical RAM.
    pub fn add_hosted_reims_direct_region(
        &mut self,
        addresses: stela_contracts::reims_hosted::Apertures,
        transport: impl stela_contracts::reims_hosted::Transport + 'static,
    ) -> Result<DeviceId, stela_contracts::reims_hosted::InstallError> {
        stela_contracts::reims_hosted::install_direct_region(&mut self.bus, addresses, transport)
    }

    /// [`Self::add_hosted_reims_direct_region`] with a guest AIC vector.
    pub fn add_hosted_reims_direct_region_with_interrupt(
        &mut self,
        addresses: stela_contracts::reims_hosted::Apertures,
        transport: impl stela_contracts::reims_hosted::Transport + 'static,
        vector: u32,
    ) -> Result<DeviceId, stela_contracts::reims_hosted::InstallError> {
        use stela_contracts::reims_hosted::{self, InstallError};
        let Some(Controller::V2(id)) = self.aic else {
            return Err(InstallError::InterruptInput);
        };
        let input = self.bus.device::<Aic2>(id)
            .and_then(|aic| aic.input_for_vector(vector))
            .ok_or(InstallError::InterruptInput)?;
        let metrics = Arc::new(reims_hosted::IrqMetrics::new());
        let id = reims_hosted::install_direct_region_with_interrupt_metrics(
            &mut self.bus,
            addresses,
            transport,
            input,
            Arc::clone(&metrics),
        )?;
        self.hosted_reims_metrics = Some(metrics);
        Ok(id)
    }

    pub fn hosted_reims_irq_stats(&self) -> Option<stela_contracts::reims_hosted::IrqStats> {
        self.hosted_reims_metrics
            .as_deref()
            .map(stela_contracts::reims_hosted::IrqMetrics::snapshot)
    }

    /// A StelaGPU call gate over `service`, its window at `physical` and
    /// its completion interrupt at `irq`.
    pub fn add_gpu_gate(
        &mut self,
        physical: u64,
        irq: AicInput,
        service: Arc<dyn stela_contracts::gate::GateService>,
    ) -> Result<(), String> {
        let window = self.gpu_gates.len();
        let device = self
            .bus
            .add(Box::new(gpu_gate::Gate::new(window, service, irq)));
        self.bus
            .map(device, physical, stela_contracts::gate::window::BYTES, 0)
            .map_err(|error| format!("StelaGPU gate placement: {error:?}"))?;
        self.gpu_gates.push(device);
        Ok(())
    }

    /// Stop every call gate as the PC stops. Answers the imports the GPUs may
    /// still reach ([`gpu_gate::Gate::stop`]).
    pub fn stop_gpu_gates(&mut self) -> u64 {
        let mut reachable = 0;
        for &gate in &self.gpu_gates {
            reachable += self
                .bus
                .device_mut::<gpu_gate::Gate>(gate)
                .expect("the gate is mapped")
                .stop();
        }
        reachable
    }
}
