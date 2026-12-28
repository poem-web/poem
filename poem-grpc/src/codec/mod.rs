//! Generic encoding and decoding.

#[cfg(feature = "json-codec")]
mod json_codec;
mod prost_codec;

use std::io::Result;

use bytes::BytesMut;
use http::{HeaderMap, header};

/// The encoder that can encode a message
pub trait Encoder: Send + 'static {
    /// The message type
    type Item: Send + 'static;

    /// Encode a message to buffer
    fn encode(&mut self, message: Self::Item, buf: &mut BytesMut) -> Result<()>;
}

/// The decoder that can decode a message
pub trait Decoder: Send + 'static {
    /// The message type
    type Item: Send + 'static;

    /// Decode a message from buffer
    fn decode(&mut self, buf: &[u8]) -> Result<Self::Item>;
}

/// Represents a type that can encode/decode a message
pub trait Codec: Default {
    /// Content types
    const CONTENT_TYPES: &'static [&'static str];

    /// The encodable message
    type Encode: Send + 'static;

    /// The decodable message
    type Decode: Send + 'static;

    /// The encoder that can encode a message
    type Encoder: Encoder<Item = Self::Encode>;

    /// The decoder that can encode a message
    type Decoder: Decoder<Item = Self::Decode>;

    /// Returns whether the specified content type is supported
    ///
    /// By default, these are the [`CONTENT_TYPES`](Self::CONTENT_TYPES),
    /// whatever their case and parameters.
    #[inline]
    fn check_content_type(&self, ct: &str) -> bool {
        Self::CONTENT_TYPES
            .iter()
            .any(|accepted| essence(ct).eq_ignore_ascii_case(essence(accepted)))
    }

    /// Create the encoder
    fn encoder(&mut self) -> Self::Encoder;

    /// Create the decoder
    fn decoder(&mut self) -> Self::Decoder;
}

/// A content type without its parameters.
fn essence(content_type: &str) -> &str {
    content_type.split(';').next().unwrap_or_default().trim()
}

/// Checks that `headers` are those of a gRPC request or response, or returns
/// the description of the error.
///
/// Their content type must be `application/grpc`, maybe with a message format
/// or parameters, or one `codec` accepts. The format isn't checked, since peers
/// don't always name the one they use.
pub(crate) fn check_grpc_content_type<T: Codec>(
    codec: &T,
    headers: &HeaderMap,
) -> std::result::Result<(), String> {
    const GRPC: &str = "application/grpc";

    let Some(value) = headers.get(header::CONTENT_TYPE) else {
        return Err("missing content-type".to_string());
    };
    let value = String::from_utf8_lossy(value.as_bytes());
    let content_type = essence(&value);
    let is_grpc = content_type
        .get(..GRPC.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(GRPC))
        && matches!(content_type.as_bytes().get(GRPC.len()), None | Some(b'+'));
    let is_codecs = || {
        T::CONTENT_TYPES
            .iter()
            .any(|accepted| content_type.eq_ignore_ascii_case(essence(accepted)))
            || codec.check_content_type(&value)
            || codec.check_content_type(content_type)
    };
    if is_grpc || is_codecs() {
        Ok(())
    } else {
        Err(format!("invalid content-type: {value}"))
    }
}

#[cfg(feature = "json-codec")]
pub use json_codec::{
    JsonCodec, JsonDecoder, JsonEncoder, JsonI64ToStringCodec, JsonI64ToStringDecoder,
    JsonI64ToStringEncoder,
};
pub use prost_codec::{ProstCodec, ProstDecoder, ProstEncoder};

#[cfg(test)]
mod tests {
    use super::*;

    /// A codec accepting `$accepts` next to `CONTENT_TYPES`.
    macro_rules! codec {
        ($name:ident, $content_type:literal, $accepts:literal) => {
            #[derive(Default)]
            struct $name(ProstCodec<(), ()>);

            impl Codec for $name {
                const CONTENT_TYPES: &'static [&'static str] = &[$content_type];

                type Encode = ();
                type Decode = ();
                type Encoder = ProstEncoder<()>;
                type Decoder = ProstDecoder<()>;

                fn check_content_type(&self, ct: &str) -> bool {
                    Self::CONTENT_TYPES.contains(&ct) || ct == $accepts
                }

                fn encoder(&mut self) -> Self::Encoder {
                    self.0.encoder()
                }

                fn decoder(&mut self) -> Self::Decoder {
                    self.0.decoder()
                }
            }
        };
    }

    codec!(MsgPack, "application/msgpack", "application/x-msgpack");
    codec!(Json, "application/json; charset=utf-8", "text/json; v=1");

    fn check(codec: &impl Codec, content_type: &'static str) -> bool {
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, content_type.parse().unwrap());
        check_grpc_content_type(codec, &headers).is_ok()
    }

    /// The types a codec accepts are its `CONTENT_TYPES`, whatever their
    /// parameters, and those its `check_content_type` does.
    #[test]
    fn content_types_of_the_codec() {
        for content_type in [
            "application/msgpack",
            "application/msgpack; v=1",
            "application/x-msgpack",
            "application/x-msgpack; v=1",
            "application/grpc",
        ] {
            assert!(check(&MsgPack::default(), content_type), "{content_type}");
        }
        assert!(!check(&MsgPack::default(), "application/json"));

        for content_type in [
            "application/json; charset=utf-8",
            "application/json;charset=UTF-8",
            "application/json",
            "text/json; v=1",
            "application/grpc+json",
        ] {
            assert!(check(&Json::default(), content_type), "{content_type}");
        }
        assert!(!check(&Json::default(), "text/json"));
    }

    /// Servers pick the codec of a request with its `check_content_type`.
    #[test]
    fn default_check_content_type() {
        let codec = ProstCodec::<(), ()>::default();
        for content_type in [
            "application/grpc",
            "application/grpc; charset=utf-8",
            "Application/gRPC",
        ] {
            assert!(codec.check_content_type(content_type), "{content_type}");
        }
        for content_type in ["", "application/grpc-web", "application/json"] {
            assert!(!codec.check_content_type(content_type), "{content_type}");
        }
        #[cfg(feature = "json-codec")]
        for content_type in [
            "application/json",
            "application/json; charset=utf-8",
            "application/json;charset=UTF-8",
        ] {
            let codec = JsonCodec::<(), ()>::default();
            assert!(codec.check_content_type(content_type), "{content_type}");
        }
    }
}
