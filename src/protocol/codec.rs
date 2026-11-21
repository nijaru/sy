use super::{ProtocolError, Result};
use bytes::Bytes;
use serde::{
    de::{DeserializeOwned, DeserializeSeed},
    Serialize,
};

pub(super) fn encode_control(message: &impl Serialize, max: usize) -> Result<Bytes> {
    // Message fields enforce their own bounds during construction.
    let payload = postcard::to_allocvec(message)
        .map_err(|_| ProtocolError::InvalidMessage("cannot encode control message"))?;
    bound_control(payload.len(), max)?;
    Ok(payload.into())
}

pub(super) fn decode_control<T: DeserializeOwned>(payload: &[u8], max: usize) -> Result<T> {
    decode_control_seed(payload, max, std::marker::PhantomData::<T>)
}

pub(super) fn decode_control_seed<'de, S: DeserializeSeed<'de>>(
    payload: &'de [u8],
    max: usize,
    seed: S,
) -> Result<S::Value> {
    bound_control(payload.len(), max)?;
    let mut deserializer = postcard::Deserializer::from_bytes(payload);
    let message = seed
        .deserialize(&mut deserializer)
        .map_err(|_| ProtocolError::InvalidMessage("invalid control message"))?;
    let tail = deserializer
        .finalize()
        .map_err(|_| ProtocolError::InvalidMessage("invalid control message"))?;
    if !tail.is_empty() {
        return Err(ProtocolError::InvalidMessage(
            "trailing control message data",
        ));
    }
    Ok(message)
}

fn bound_control(len: usize, max: usize) -> Result<()> {
    if len > max {
        return Err(ProtocolError::PayloadTooLarge { len, max });
    }
    Ok(())
}
