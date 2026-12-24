use bao1x_api::bio::*;
use bao1x_api::bio_resources::*;
use num_traits::*;
use rkyv::option::ArchivedOption;
use utralib::*;
use xous::{CID, MemoryAddress, Message, send_message};
use xous_ipc::Buffer;

pub struct Bio {
    conn: CID,
}

impl Bio {
    pub fn new() -> Self {
        let xns = xous_api_names::XousNames::new().unwrap();
        let conn = xns.request_connection_blocking(BIO_SERVER_NAME).expect("couldn't connect to BIO server");
        Self { conn }
    }
}

pub struct CoreCsr {
    pub csr: CSR<u32>,
}
impl CoreCsr {
    pub fn from_handle(handle: &CoreHandle) -> Self {
        let pointer = unsafe { handle.handle() };
        // safety: this structure tracks the lifetime of the handle, and is therefore safe.
        Self { csr: CSR::new(pointer as *mut u32) }
    }
}

impl Bio {
    /// Change a core's quantum frequency at runtime (keeps other cores'
    /// external clock selections intact).
    pub fn set_core_clock_hz(&self, core: BioCore, hz: u32) {
        send_message(
            self.conn,
            Message::new_blocking_scalar(
                BioOp::SetCoreClock.to_usize().unwrap(),
                core as usize,
                hz as usize,
                0,
                0,
            ),
        )
        .expect("SetCoreClock failed");
    }

    /// Read the BIO SFR_CTRL register (core run state).
    pub fn ctrl(&self) -> u32 {
        match send_message(
            self.conn,
            Message::new_blocking_scalar(BioOp::GetCtrl.to_usize().unwrap(), 0, 0, 0, 0),
        )
        .expect("GetCtrl failed")
        {
            xous::Result::Scalar5(_, v, _, _, _) => v as u32,
            _ => 0,
        }
    }

    pub fn event_status(&self) -> u32 {
        match send_message(
            self.conn,
            Message::new_blocking_scalar(BioOp::GetEventStatus.to_usize().unwrap(), 0, 0, 0, 0),
        )
        .expect("GetEventStatus failed")
        {
            xous::Result::Scalar5(_, v, _, _, _) => v as u32,
            _ => 0,
        }
    }

    pub fn peek_sfr(&self, word_offset: usize) -> u32 {
        match send_message(
            self.conn,
            Message::new_blocking_scalar(BioOp::PeekSfr.to_usize().unwrap(), word_offset, 0, 0, 0),
        )
        .expect("PeekSfr failed")
        {
            xous::Result::Scalar5(_, v, _, _, _) => v as u32,
            _ => 0,
        }
    }

    pub fn debug_word(&self, core: BioCore) -> u32 {
        match send_message(
            self.conn,
            Message::new_blocking_scalar(BioOp::GetDebug.to_usize().unwrap(), core as usize, 0, 0, 0),
        )
        .expect("GetDebug failed")
        {
            xous::Result::Scalar5(_, v, _, _, _) => v as u32,
            _ => 0,
        }
    }

    /// Read the BIO SFR_EXTCLOCK register (external clock pins + use bits).
    pub fn extclock(&self) -> u32 {
        match send_message(
            self.conn,
            Message::new_blocking_scalar(BioOp::GetExtClock.to_usize().unwrap(), 0, 0, 0, 0),
        )
        .expect("GetExtClock failed")
        {
            xous::Result::Scalar5(_, v, _, _, _) => v as u32,
            _ => 0,
        }
    }
}

#[cfg(feature = "std")]
impl<'a> BioApi<'a> for Bio {
    fn init_core(
        &mut self,
        core: BioCore,
        code: (&[u8], Option<u32>),
        config: CoreConfig,
    ) -> Result<Option<u32>, BioError> {
        let mut config = CoreInitRkyv {
            core,
            offset: 0,
            pad_word: None,
            actual_freq: None,
            config,
            code: [0u8; 4096],
            code_len: 0,
            result: BioError::Uninit,
        };
        config.code[..code.0.len()].copy_from_slice(code.0);
        config.code_len = code.0.len();
        config.pad_word = code.1;
        // this should automatically allocate 2 pages because the sizeof() type of CoreInitRkyv is over 4096
        let mut buf = Buffer::into_buf(config).unwrap();
        buf.lend_mut(self.conn, BioOp::InitCore.to_u32().unwrap())
            .map_err(|e| <xous::Error as Into<BioError>>::into(e))?;
        let returned_config = buf.as_flat::<CoreInitRkyv, _>().unwrap();

        match returned_config.result {
            ArchivedBioError::None => {
                if let ArchivedOption::Some(freq) = returned_config.actual_freq {
                    Ok(Some(freq.to_native()))
                } else {
                    Ok(None)
                }
            }
            ArchivedBioError::Uninit => panic!("Error in message passing"),
            ArchivedBioError::InvalidCore => Err(BioError::InvalidCore),
            ArchivedBioError::NoFreeMachines => Err(BioError::NoFreeMachines),
            ArchivedBioError::ResourceInUse => Err(BioError::ResourceInUse),
            ArchivedBioError::Oom => Err(BioError::Oom),
            _ => Err(BioError::InternalError),
        }
    }

    fn de_init_core(&mut self, core: BioCore) -> Result<(), BioError> {
        send_message(
            self.conn,
            Message::new_blocking_scalar(BioOp::DeInitCore.to_usize().unwrap(), core as usize, 0, 0, 0),
        )
        .map_err(|e| <xous::Error as Into<BioError>>::into(e))?;
        Ok(())
    }

    unsafe fn get_core_handle(&self, fifo: Fifo) -> Result<Option<CoreHandle>, BioError> {
        match send_message(
            self.conn,
            Message::new_blocking_scalar(BioOp::GetCoreHandle.to_usize().unwrap(), fifo as usize, 0, 0, 0),
        )
        .map_err(|e| <xous::Error as Into<BioError>>::into(e))?
        {
            xous::Result::Scalar5(_, valid, _, _, _) => {
                if valid == 0 {
                    // no handles available
                    return Ok(None);
                }
                let base = match fifo {
                    Fifo::Fifo0 => utralib::HW_BIO_FIFO0_BASE,
                    Fifo::Fifo1 => utralib::HW_BIO_FIFO1_BASE,
                    Fifo::Fifo2 => utralib::HW_BIO_FIFO2_BASE,
                    Fifo::Fifo3 => utralib::HW_BIO_FIFO3_BASE,
                };
                // the actual mapping is requested in the process space of the caller: this allows
                // us to directly interact with the BIO without having to use a syscall.
                if let Ok(virtual_page) = xous::map_memory(
                    MemoryAddress::new(base),
                    None,
                    utralib::HW_BIO_FIFO0_MEM_LEN,
                    xous::MemoryFlags::R | xous::MemoryFlags::W,
                ) {
                    Ok(Some(CoreHandle::new(
                        self.conn,
                        virtual_page.as_ptr() as usize,
                        arbitrary_int::u2::from_u32(fifo as u32),
                    )))
                } else {
                    Err(BioError::Oom)
                }
            }
            _ => unimplemented!("Unhandled return type on get_core_handle()"),
        }
    }

    fn update_bio_freq(&mut self, freq: u32) -> u32 {
        match send_message(
            self.conn,
            Message::new_blocking_scalar(BioOp::UpdateBioFreq.to_usize().unwrap(), freq as usize, 0, 0, 0),
        )
        .map_err(|e| <xous::Error as Into<BioError>>::into(e))
        .unwrap()
        {
            xous::Result::Scalar5(_, freq, _, _, _) => freq as u32,
            _ => unimplemented!("Unhandled return type"),
        }
    }

    fn prep_freq_change(&mut self, into_wfi: bool) {
        send_message(
            self.conn,
            Message::new_blocking_scalar(
                BioOp::PrepFreqChange.to_usize().unwrap(),
                if into_wfi { 1 } else { 0 },
                0,
                0,
                0,
            ),
        )
        .ok();
    }

    fn get_bio_freq(&self) -> u32 {
        match send_message(
            self.conn,
            Message::new_blocking_scalar(BioOp::GetBioFreq.to_usize().unwrap(), 0, 0, 0, 0),
        )
        .map_err(|e| <xous::Error as Into<BioError>>::into(e))
        .unwrap()
        {
            xous::Result::Scalar5(_, freq, _, _, _) => freq as u32,
            _ => unimplemented!("Unhandled return type"),
        }
    }

    fn get_core_freq(&self, core: BioCore) -> Option<u32> {
        match send_message(
            self.conn,
            Message::new_blocking_scalar(BioOp::GetCoreFreq.to_usize().unwrap(), core as usize, 0, 0, 0),
        )
        .map_err(|e| <xous::Error as Into<BioError>>::into(e))
        .unwrap()
        {
            xous::Result::Scalar5(_, freq, valid, _, _) => {
                if valid != 0 {
                    Some(freq as u32)
                } else {
                    None
                }
            }
            _ => unimplemented!("Unhandled return type"),
        }
    }

    fn get_version(&self) -> u32 {
        match send_message(
            self.conn,
            Message::new_blocking_scalar(BioOp::GetVersion.to_usize().unwrap(), 0, 0, 0, 0),
        )
        .map_err(|e| <xous::Error as Into<BioError>>::into(e))
        .unwrap()
        {
            xous::Result::Scalar5(_, version, _, _, _) => version as u32,
            _ => unimplemented!("Unhandled return type"),
        }
    }

    fn set_core_state(&mut self, which: [CoreRunSetting; 4]) -> Result<(), BioError> {
        send_message(
            self.conn,
            Message::new_blocking_scalar(
                BioOp::CoreState.to_usize().unwrap(),
                which[0] as usize,
                which[1] as usize,
                which[2] as usize,
                which[3] as usize,
            ),
        )
        .map_err(|e| <xous::Error as Into<BioError>>::into(e))?;
        Ok(())
    }

    fn setup_dma_windows(&mut self, windows: DmaFilterWindows) -> Result<(), BioError> {
        let buf = Buffer::into_buf(windows).unwrap();
        buf.lend(self.conn, BioOp::DmaWindows.to_u32().unwrap())
            .map_err(|e| <xous::Error as Into<BioError>>::into(e))?;
        Ok(())
    }

    fn setup_fifo_event_triggers(&mut self, config: FifoEventConfig) -> Result<(), BioError> {
        let buf = Buffer::into_buf(config).unwrap();
        buf.lend(self.conn, BioOp::FifoEventTriggers.to_u32().unwrap())
            .map_err(|e| <xous::Error as Into<BioError>>::into(e))?;
        Ok(())
    }

    fn setup_io_config(&mut self, config: IoConfig) -> Result<(), BioError> {
        let buf = Buffer::into_buf(config).unwrap();
        buf.lend(self.conn, BioOp::IoConfig.to_u32().unwrap())
            .map_err(|e| <xous::Error as Into<BioError>>::into(e))?;
        Ok(())
    }

    fn setup_irq_config(&mut self, config: IrqConfig) -> Result<(), BioError> {
        let buf = Buffer::into_buf(config).unwrap();
        buf.lend(self.conn, BioOp::IrqConfig.to_u32().unwrap())
            .map_err(|e| <xous::Error as Into<BioError>>::into(e))?;
        Ok(())
    }

    fn debug(&self, core: BioCore) {
        send_message(
            self.conn,
            Message::new_blocking_scalar(BioOp::Debug.to_usize().unwrap(), core as usize, 0, 0, 0),
        )
        .unwrap();
    }
}

#[cfg(feature = "std")]
impl BioResources for Bio {
    fn claim_resources(&self, spec: &ResourceSpec) -> Result<ResourceGrant, ResourceError> {
        let request = ClaimResourcesRequest { spec: spec.clone(), grant: None, error: ResourceError::None };
        let mut buf = Buffer::into_buf(request).unwrap();
        buf.lend_mut(self.conn, BioOp::ClaimResources.to_u32().unwrap())
            .map_err(|_| ResourceError::InternalError)?;
        let response = buf.to_original::<ClaimResourcesRequest, _>().unwrap();
        match response.error {
            ResourceError::None => response.grant.ok_or(ResourceError::InternalError),
            e => Err(e),
        }
    }

    fn release_resources(&self, grant_id: u32) -> Result<(), ResourceError> {
        match send_message(
            self.conn,
            Message::new_blocking_scalar(
                BioOp::ReleaseResources.to_usize().unwrap(),
                grant_id as usize,
                0,
                0,
                0,
            ),
        ) {
            Ok(xous::Result::Scalar5(_, result, _, _, _)) => {
                if result == 0 {
                    Ok(())
                } else {
                    Err(ResourceError::InvalidGrantId(grant_id))
                }
            }
            _ => Err(ResourceError::InternalError),
        }
    }

    fn resource_availability(&self) -> Result<ResourceAvailability, BioError> {
        let response = ResourceAvailabilityResponse { availability: ResourceAvailability::default() };
        let mut buf = Buffer::into_buf(response).unwrap();
        buf.lend_mut(self.conn, BioOp::ResourceAvailability.to_u32().unwrap())
            .map_err(|e| <xous::Error as Into<BioError>>::into(e))?;
        let response = buf.to_original::<ResourceAvailabilityResponse, _>().unwrap();
        Ok(response.availability)
    }

    fn check_resources(&self, spec: &ResourceSpec) -> Result<(), ResourceError> {
        let request = ClaimResourcesRequest { spec: spec.clone(), grant: None, error: ResourceError::None };
        let mut buf = Buffer::into_buf(request).unwrap();
        buf.lend_mut(self.conn, BioOp::CheckResources.to_u32().unwrap())
            .map_err(|_| ResourceError::InternalError)?;
        let response = buf.to_original::<ClaimResourcesRequest, _>().unwrap();
        match response.error {
            ResourceError::None => Ok(()),
            e => Err(e),
        }
    }

    fn check_resources_batch(&self, specs: &[ResourceSpec]) -> Result<(), ResourceError> {
        let request = CheckResourcesBatchRequest { specs: specs.to_vec(), error: ResourceError::None };
        let mut buf = Buffer::into_buf(request).unwrap();
        buf.lend_mut(self.conn, BioOp::CheckResourcesBatch.to_u32().unwrap())
            .map_err(|_| ResourceError::InternalError)?;
        let response = buf.to_original::<CheckResourcesBatchRequest, _>().unwrap();
        match response.error {
            ResourceError::None => Ok(()),
            e => Err(e),
        }
    }

    fn claim_dynamic_pin(&self, pin: u8, claimer: &str) -> Result<(), ResourceError> {
        let request = DynamicPinRequest { pin, claimer: claimer.to_string(), error: ResourceError::None };
        let mut buf = Buffer::into_buf(request).unwrap();
        buf.lend_mut(self.conn, BioOp::ClaimDynamicPin.to_u32().unwrap())
            .map_err(|_| ResourceError::InternalError)?;
        let response = buf.to_original::<DynamicPinRequest, _>().unwrap();
        match response.error {
            ResourceError::None => Ok(()),
            e => Err(e),
        }
    }

    fn release_dynamic_pin(&self, pin: u8, claimer: &str) -> Result<(), ResourceError> {
        let request = DynamicPinRequest { pin, claimer: claimer.to_string(), error: ResourceError::None };
        let mut buf = Buffer::into_buf(request).unwrap();
        buf.lend_mut(self.conn, BioOp::ReleaseDynamicPin.to_u32().unwrap())
            .map_err(|_| ResourceError::InternalError)?;
        let response = buf.to_original::<DynamicPinRequest, _>().unwrap();
        match response.error {
            ResourceError::None => Ok(()),
            e => Err(e),
        }
    }

    fn set_core_run_state(&self, grant: &ResourceGrant, start: bool) {
        let mut run_states = [CoreRunSetting::Unchanged; 4];
        for core in grant.cores.iter() {
            run_states[*core as usize] = if start { CoreRunSetting::Start } else { CoreRunSetting::Stop };
        }

        send_message(
            self.conn,
            Message::new_blocking_scalar(
                BioOp::CoreState.to_usize().unwrap(),
                run_states[0] as usize,
                run_states[1] as usize,
                run_states[2] as usize,
                run_states[3] as usize,
            ),
        )
        .unwrap();
    }
}
