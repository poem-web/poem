use std::{
    fmt::{self, Debug, Formatter},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use crate::Metadata;

/// The metadata sent after the messages of a [`Response`](crate::Response).
///
/// It is a handle: its clones share the same metadata. This lets the stream of
/// a streaming response, which outlives the `Response`, set or read them at its
/// end.
///
/// # Server
///
/// Attach it with [`Response::with_trailers`](crate::Response::with_trailers).
/// It is read once the response stream has ended, so values can be set until
/// then:
///
/// ```rust
/// use poem_grpc::{Response, Status, Streaming, Trailers};
///
/// fn numbers() -> Response<Streaming<i32>> {
///     let trailers = Trailers::new();
///     let handle = trailers.clone();
///     Response::new_streaming(async_stream::try_stream! {
///         for i in 0..3 {
///             yield i;
///         }
///         handle.insert("x-count", "3");
///     })
///     .with_trailers(trailers)
/// }
/// ```
///
/// A handler that returns the `Response` of a client call passes on its
/// trailers, and can add its own to [`Response::trailers`]: they replace those
/// received with the same key.
///
/// [`Response::trailers`]: crate::Response::trailers
///
/// They are also sent if the stream ends with an error, along with the
/// metadata of its [`Status`](crate::Status), which takes precedence for a key
/// in both. A handler that fails before returning a response only has the
/// latter. Headers that gRPC or HTTP use themselves, such as `grpc-status`,
/// are left out, and the size limit described in
/// [`Status::with_metadata`](crate::Status::with_metadata) applies.
///
/// # Client
///
/// Get them with [`Response::trailers`](crate::Response::trailers). For a
/// streaming response they are empty until the stream has returned `None`, so
/// keep a handle to read them then:
///
/// ```rust
/// use futures_util::TryStreamExt;
/// use poem_grpc::{Response, Status, Streaming};
///
/// async fn count(resp: Response<Streaming<i32>>) -> Result<Option<String>, Status> {
///     let trailers = resp.trailers().clone();
///     let mut stream = resp.into_inner();
///     while let Some(value) = stream.try_next().await? {
///         println!("{value}");
///     }
///     Ok(trailers.get("x-count"))
/// }
/// ```
///
/// Nothing is added to them if the call fails: what the server sent is in
/// [`Status::metadata`](crate::Status::metadata) then.
#[derive(Clone, Default)]
pub struct Trailers(Arc<Mutex<Metadata>>);

impl Debug for Trailers {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Trailers").field(&*self.lock()).finish()
    }
}

impl Trailers {
    /// Create empty `Trailers`
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    // The metadata is valid even if a thread panicked holding the lock, which
    // the methods below do on an invalid key or value.
    fn lock(&self) -> MutexGuard<'_, Metadata> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Adds the trailers received at the end of a response. The values that a
    /// handler passing the response on has already set replace those received.
    pub(crate) fn receive(&self, received: Metadata) {
        let mut metadata = self.lock();
        let set = std::mem::replace(&mut *metadata, received);
        metadata.headers.extend(set.headers);
    }

    /// Returns a copy of the metadata.
    pub fn metadata(&self) -> Metadata {
        self.lock().clone()
    }

    /// Returns the ascii value associated with the key.
    pub fn get(&self, key: impl AsRef<str>) -> Option<String> {
        self.lock().get(key).map(ToString::to_string)
    }

    /// Returns the decoded binary value associated with the key.
    pub fn get_bin(&self, key: impl AsRef<str>) -> Option<Vec<u8>> {
        self.lock().get_bin(key)
    }

    /// Appends an ascii entry.
    pub fn append(&self, key: impl AsRef<str>, value: impl Into<String>) {
        self.lock().append(key, value);
    }

    /// Appends a binary entry.
    pub fn append_bin(&self, key: impl AsRef<str>, value: impl AsRef<[u8]>) {
        self.lock().append_bin(key, value);
    }

    /// Inserts an ascii entry.
    pub fn insert(&self, key: impl AsRef<str>, value: impl Into<String>) {
        self.lock().insert(key, value);
    }

    /// Inserts a binary entry.
    pub fn insert_bin(&self, key: impl AsRef<str>, value: impl AsRef<[u8]>) {
        self.lock().insert_bin(key, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clones_share_metadata() {
        let trailers = Trailers::new();
        let handle = trailers.clone();
        handle.insert("x-count", "1");
        handle.append("x-count", "2");
        handle.insert_bin("x-raw", [0]);
        handle.append_bin("x-raw", [255]);
        assert_eq!(trailers.get("x-count").as_deref(), Some("1"));
        assert_eq!(trailers.get_bin("x-raw"), Some(vec![0]));

        // A copy, unlike the clones.
        let metadata = trailers.metadata();
        handle.insert("x-count", "3");
        assert_eq!(metadata.get_all("x-count").collect::<Vec<_>>(), ["1", "2"]);
        assert_eq!(
            metadata.get_bin_all("x-raw").collect::<Vec<_>>(),
            [[0], [255]]
        );
        assert_eq!(trailers.get("x-count").as_deref(), Some("3"));
    }

    /// A panic on an invalid key doesn't break the response of a handler that
    /// recovers from it.
    #[test]
    fn usable_after_panic() {
        let trailers = Trailers::new();
        trailers.insert("x-count", "1");
        let handle = trailers.clone();
        std::thread::spawn(move || handle.insert("not valid", "1"))
            .join()
            .unwrap_err();
        assert_eq!(trailers.get("x-count").as_deref(), Some("1"));
    }
}
