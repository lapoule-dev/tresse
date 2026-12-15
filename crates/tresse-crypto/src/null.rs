use tresse_proto::PayloadType;

use crate::{CryptoError, CryptoModule, Opened, Sealed};

/// No protection: the inner frame travels as is. For the bench and trusted
/// networks only.
#[derive(Debug, Default, Clone, Copy)]
pub struct NullModule;

fn copy(src: &[u8], out: &mut [u8]) -> Result<usize, CryptoError> {
    let dst = out
        .get_mut(..src.len())
        .ok_or(CryptoError::BufferTooSmall)?;
    dst.copy_from_slice(src);
    Ok(src.len())
}

impl CryptoModule for NullModule {
    fn payload_type(&self) -> PayloadType {
        PayloadType::IP
    }

    fn seal(&mut self, frame: &[u8], out: &mut [u8]) -> Result<Sealed, CryptoError> {
        copy(frame, out).map(Sealed::Payload)
    }

    fn open(&mut self, payload: &[u8], out: &mut [u8]) -> Result<Opened, CryptoError> {
        copy(payload, out).map(Opened::Frame)
    }

    fn drain(&mut self, _out: &mut [u8]) -> Result<Sealed, CryptoError> {
        Ok(Sealed::Nothing)
    }

    fn tick(&mut self, _out: &mut [u8]) -> Result<Sealed, CryptoError> {
        Ok(Sealed::Nothing)
    }
}
