use crate::messages::ConnectionContext;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Storage::InstallableFileSystems::{
    FilterConnectCommunicationPort, FilterSendMessage,
};

/// Wrapper around the Windows Minifilter Communication Port handle.
pub struct FilterPort {
    handle: HANDLE,
}

unsafe impl Send for FilterPort {}
unsafe impl Sync for FilterPort {}

impl FilterPort {
    /// Connects to a minifilter communication port by name, passing connection context.
    ///
    /// The port name must start with a backslash (e.g. `\NovaCachePort`).
    pub fn connect(
        port_name: &str,
        context: &ConnectionContext,
    ) -> Result<Self, windows::core::Error> {
        let port_name_u16: Vec<u16> = port_name.encode_utf16().chain(std::iter::once(0)).collect();
        let pcwstr = PCWSTR::from_raw(port_name_u16.as_ptr());

        let handle = unsafe {
            FilterConnectCommunicationPort(
                pcwstr,
                0,
                Some(context as *const _ as *const std::ffi::c_void),
                std::mem::size_of::<ConnectionContext>() as u16,
                None,
            )?
        };

        Ok(Self { handle })
    }

    /// Sends a message to the minifilter and blocks waiting for a response.
    pub fn send_message(
        &self,
        request: &[u8],
        response: &mut [u8],
    ) -> Result<u32, windows::core::Error> {
        let mut bytes_returned = 0u32;

        unsafe {
            FilterSendMessage(
                self.handle,
                request.as_ptr() as *const _,
                request.len() as u32,
                Some(response.as_mut_ptr() as *mut _),
                response.len() as u32,
                &mut bytes_returned,
            )?;
        }

        Ok(bytes_returned)
    }

    pub fn detach_l2_backend(&self, backend_id: u32) -> Result<(), windows::core::Error> {
        let req = crate::messages::DriverRequest::new_detach_l2_backend(backend_id);
        let mut resp = [0u8; std::mem::size_of::<crate::messages::DriverStats>()];
        let _ = self.send_message(bytemuck::bytes_of(&req), &mut resp)?;
        Ok(())
    }

    pub fn attach_l2_backend(
        &self,
        backend_id: u32,
        nt_path: &str,
    ) -> Result<(), windows::core::Error> {
        let req = crate::messages::DriverRequest::new_attach_l2_backend(backend_id, nt_path);
        let mut resp = [0u8; std::mem::size_of::<crate::messages::DriverStats>()];
        let _ = self.send_message(bytemuck::bytes_of(&req), &mut resp)?;
        Ok(())
    }

    pub fn get_l2_status_mask(&self) -> Result<(u64, u64), windows::core::Error> {
        let req = crate::messages::DriverRequest::new_get_l2_status_mask();
        let mut resp = [0u8; std::mem::size_of::<crate::messages::DriverStats>()];
        let _ = self.send_message(bytemuck::bytes_of(&req), &mut resp)?;
        let stats: &crate::messages::DriverStats = bytemuck::from_bytes(&resp);
        Ok((stats.read_operations, stats.write_operations))
    }

    /// Clear a kernel file-invalidation fence once user-mode has purged all cached blocks for `(volume_id, file_id)`.
    pub fn clear_file_fence(&self, volume_id: u32, file_id: u64) -> Result<(), windows::core::Error> {
        let req = crate::messages::DriverRequest::new_clear_file_fence(volume_id, file_id);
        let mut resp = [0u8; std::mem::size_of::<crate::messages::DriverStats>()];
        let _ = self.send_message(bytemuck::bytes_of(&req), &mut resp)?;
        Ok(())
    }

    /// Push per-backend zero-regression queue cap & multi-chunk bypass hints to the kernel driver.
    pub fn set_l2_backend_hints(
        &self,
        backend_id: u32,
        is_hot_stripe: bool,
        max_batch_chunks: u8,
        max_inflight: u8,
    ) -> Result<(), windows::core::Error> {
        let req = crate::messages::DriverRequest::new_set_l2_backend_hints(
            backend_id,
            is_hot_stripe,
            max_batch_chunks,
            max_inflight,
        );
        let mut resp = [0u8; std::mem::size_of::<crate::messages::DriverStats>()];
        let _ = self.send_message(bytemuck::bytes_of(&req), &mut resp)?;
        Ok(())
    }
}

impl Drop for FilterPort {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_port_connect_fails_when_driver_not_loaded() {
        let ctx = ConnectionContext::new(0, "", "I:\\l2_cache.dat");
        // Connecting to a non-existent port should return an error, not panic.
        let res = FilterPort::connect("\\NovaCacheNonExistentPort", &ctx);
        assert!(res.is_err());
    }
}
