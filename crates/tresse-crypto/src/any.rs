//! A module chosen at run time (configuration), behind one type.

use tresse_proto::PayloadType;

use crate::{CryptoError, CryptoModule, NullModule, Opened, Sealed, WgEmbedded};

/// One of the crypto modules, picked by configuration.
#[derive(Debug)]
pub enum AnyModule {
    Null(NullModule),
    Wg(Box<WgEmbedded>),
}

impl CryptoModule for AnyModule {
    fn payload_type(&self) -> PayloadType {
        match self {
            AnyModule::Null(m) => m.payload_type(),
            AnyModule::Wg(m) => m.payload_type(),
        }
    }
    fn seal(&mut self, frame: &[u8], out: &mut [u8]) -> Result<Sealed, CryptoError> {
        match self {
            AnyModule::Null(m) => m.seal(frame, out),
            AnyModule::Wg(m) => m.seal(frame, out),
        }
    }
    fn open(&mut self, payload: &[u8], out: &mut [u8]) -> Result<Opened, CryptoError> {
        match self {
            AnyModule::Null(m) => m.open(payload, out),
            AnyModule::Wg(m) => m.open(payload, out),
        }
    }
    fn drain(&mut self, out: &mut [u8]) -> Result<Sealed, CryptoError> {
        match self {
            AnyModule::Null(m) => m.drain(out),
            AnyModule::Wg(m) => m.drain(out),
        }
    }
    fn tick(&mut self, out: &mut [u8]) -> Result<Sealed, CryptoError> {
        match self {
            AnyModule::Null(m) => m.tick(out),
            AnyModule::Wg(m) => m.tick(out),
        }
    }
}
