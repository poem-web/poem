# Changelog
All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

# [0.6.0] - Unreleased

This changelog also covers `poem-grpc-build` 0.6.0.

## Breaking changes

- Upgrade to Poem 4 and require Rust 1.94. Update `poem-grpc` and `poem-grpc-build` together, then regenerate checked-in generated code. [Migration guide](../docs/migration-4.0.md)
- Use the 0.6 runtime/build release line for generated APIs referring to Poem 4 types. Prost remains on 0.14; this release updates it to 0.14.4 and migrates the generator to Syn 3/prettyplease 0.3. [#1198](https://github.com/poem-web/poem/pull/1198)
- The client fails a call with the code the gRPC spec gives its error instead of `Internal`: `Unavailable` if it can't reach the server, or if the connection breaks or the server closes it before the response is complete; if the server resets the call's HTTP/2 stream, `Unavailable` (`REFUSED_STREAM`), `Cancelled` (`CANCEL`), `ResourceExhausted` (`ENHANCE_YOUR_CALM`), `PermissionDenied` (`INADEQUATE_SECURITY`) or `Internal` (any other reason); and for a non-200 response without `grpc-status`, `Unauthenticated` (401), `PermissionDenied` (403), `Unimplemented` (404), `Unavailable` (429, 502, 503, 504), `Internal` (400) or `Unknown` (any other). A non-200 response with a `grpc-status` fails with that status instead, and a missing or invalid `grpc-status` is `Unknown`. A 200 response that isn't gRPC, i.e. whose `content-type` isn't `application/grpc` or one that the codec accepts, such as a proxy's login page, is `Unknown` too, with a message naming its type; it used to be read as a gRPC message. Code matching on `Internal` for these errors needs updating.
- A server handler reading its request stream gets `Cancelled` instead of `Internal` when the client resets the stream or disconnects. That includes a reset with `NO_ERROR`, as sent by grpclib, which used to look like the end of the request; this requires hyper 1.13.1.
- A client made with `from_endpoint` gives an error returned by the endpoint the code its HTTP status has over the network, e.g. `Unimplemented` for a service that isn't on the router, instead of `Internal` for all but a 503. An error with status 500, the default, is still `Internal`.

## Fixed

- Prefer `application/grpc+json` over `application/json` in `JsonCodec::CONTENT_TYPES`, so clients send the gRPC JSON content type. Both content types remain accepted. [#1191](https://github.com/poem-web/poem/pull/1191)
- Serve original reflection descriptor bytes (preserving unknown fields), return transitive file dependencies, and answer extension queries for both `grpc.reflection.v1` and `v1alpha`. [#1196](https://github.com/poem-web/poem/pull/1196)
- Fix HTTP/2 connections being closed (`GOAWAY ENHANCE_YOUR_CALM`) under concurrent calls, which failed every call in flight with `client error (SendRequest)`: each call made h2 count a reset, and h2 closes the connection after 1024 of them. The client now reads a unary or client-streaming response up to its trailers, also when the call fails, and sends a unary or server-streaming request's END_STREAM with its message; the server reads a unary or server-streaming request to its end before calling the handler. [#1233](https://github.com/poem-web/poem/issues/1233), [#1236](https://github.com/poem-web/poem/pull/1236)
- Send `ClientConfigBuilder::user_agent` as the `User-Agent` header instead of `Origin`. [#1236](https://github.com/poem-web/poem/pull/1236)
- Send `ClientConfigBuilder::origin` as the scheme and authority only, e.g. `http://example.com` instead of `http://example.com/`, so servers matching origins exactly (such as `Cors::allow_origin`) accept it.
- End a client-streaming or bidirectional request with an error, resetting the HTTP/2 stream, when its input stream yields an `Err` or a message fails to encode, and fail the call with that error. The request used to end cleanly, so the server took the messages sent so far for the whole input; a message that failed to encode was skipped.
- Don't leave part of a message that fails to encode in front of the next message, which corrupted it.
- Percent-encode `%` in `grpc-message`, so a status message containing `%` (e.g. `code %41` or `10%AB`) is no longer decoded into different text or lost.
- Keep a `grpc-message` that isn't validly encoded instead of dropping it: raw bytes and invalid escapes are kept, and invalid UTF-8 is replaced with U+FFFD, as the gRPC spec requires.
- End a server response with an `Internal` status when one of its messages fails to encode. The message used to be skipped and the response ended with an OK status, so a streaming client silently missed it and a unary client reported `missing response message` instead of the encoder's error.
- Require h2 0.4.21, which remembers more of the streams it has reset. With an older one, a server answering many calls before their end, e.g. to an unknown path, closed the connection (`GOAWAY ENHANCE_YOUR_CALM`), failing the other calls on it.
- End the request of a client-streaming or bidirectional call when the call ends, by resetting its HTTP/2 stream with `CANCEL`: when a client-streaming call returns, and when the response stream of a bidirectional one ends or is dropped. The client used to go on sending the messages of its input, so the server's handler waited for them, and the stream stayed open, until the input ended. Code that drops the response stream but relies on the rest of the request being sent must keep reading it to its end. A request the server leaves no flow-control window for is only reset once there is some.

## Added

- Add `RouteGrpc::with_reflection`, whose `ListServices` advertises the services added to the router that the registered descriptors define, plus reflection itself, instead of every service in the descriptors. Add `Reflection::advertise_services` to narrow the advertised list down to the given names, in that order (the reflection service itself stays listed only if named, see `Reflection::SERVICE_NAMES`). Symbol and file lookups are unaffected, and adding `Reflection::build()` via `add_service` keeps advertising every service in the descriptors. [#1223](https://github.com/poem-web/poem/pull/1223)
- Add `MethodType` so middlewares can tell streaming calls from unary ones, e.g. to skip a request timeout on client streams. See its docs for which middlewares see it. [#1231](https://github.com/poem-web/poem/pull/1231)
- Add `RouteGrpc::middleware` to apply a middleware to all services, and `Service::METHODS`, the `MethodType` table of a service. [#1231](https://github.com/poem-web/poem/pull/1231)
- Add `ClientConfigBuilder::http2_max_concurrent_reset_streams` and `http2_max_local_error_reset_streams`, so a client whose calls are often cancelled (timeouts, dropped response streams) can keep its connection open instead of h2 closing it with `GOAWAY` once late frames on reset streams reach the limit.

## Changed

- Validate unary and client-streaming responses more strictly: the client reports a non-OK `grpc-status` sent in the trailers after the response message, and returns `Internal` for a second response message or a response without trailers, all of which it previously accepted. A rejected response (non-200, not gRPC, unsupported `grpc-encoding`) or a failed call is read to its end, up to 64 KiB and for up to a second, before the error is returned; if the connection breaks meanwhile, the call still fails with the first error. This needs the timer of the Tokio runtime: a runtime built by hand must call `enable_time` or `enable_all`, or a failing call panics. [#1233](https://github.com/poem-web/poem/issues/1233), [#1236](https://github.com/poem-web/poem/pull/1236)
- Unary and server-streaming server handlers are called only once the request stream has ended (as in tonic), and a second request message returns `Internal`. A client that never ends the request stream no longer reaches the handler. [#1233](https://github.com/poem-web/poem/issues/1233), [#1236](https://github.com/poem-web/poem/pull/1236)
- Drop a `content-length` header forwarded in the request metadata of a client call; it never describes the outgoing body, and h2 rejects the stream when it doesn't match. [#1233](https://github.com/poem-web/poem/issues/1233), [#1236](https://github.com/poem-web/poem/pull/1236)
- Index reflection symbols with protobuf scoping: fields and oneofs under their message, enum values as siblings of their enum, and extensions under their scope, so `FileContainingSymbol` finds them and a field can no longer shadow a message with the same name. Register each descriptor file name once (first wins), so files shared between sets don't list their services twice, and serve the built-in reflection and health descriptors under their canonical paths (`grpc/health/v1/health.proto`, ...), so a user file named `health.proto` or `reflection.proto` is no longer replaced by them. [#1221](https://github.com/poem-web/poem/pull/1221)
- Skip transitive dependencies already sent earlier on the same reflection stream, as the reflection protocol allows. The requested file itself is always returned. [#1222](https://github.com/poem-web/poem/pull/1222)
- Report reflection lookups that find nothing (unknown file, symbol, extension or type) in-band as an `ErrorResponse` and keep the stream open; a request without a `message_request` still ends the stream with `InvalidArgument`. `AllExtensionNumbersOfType` returns an empty list for a known type without extensions, and extension queries now match extensions whose extendee protoc wrote with a leading dot. [#1222](https://github.com/poem-web/poem/pull/1222)
- Reduce the size of `Status` by boxing its private metadata; public accessors remain unchanged. [#1191](https://github.com/poem-web/poem/pull/1191)

# [0.5.9] 2025-12-23

- Add `poem_grpc_build::Config::enum_attribute` and `message_attribute` for generated enum/oneof and message attributes. [54c42e32](https://github.com/poem-web/poem/commit/54c42e32)

# [0.5.8] 2025-12-23

- Upgrade Prost/prost-build/prost-types from 0.13 to 0.14; update the Tonic interop example dependency. Keep the generated-code and application Prost versions aligned. [#1078](https://github.com/poem-web/poem/pull/1078)

# [0.5.7] 2025-07-28

- Refresh the shared Poem dependency to 3.1.12. [f3cfdd8b](https://github.com/poem-web/poem/commit/f3cfdd8b)

# [0.5.6]

- Bump `webpki-roots` to 1.0

# [0.5.5] 2025-05-03

- poem-grpc-build: add more methods to config [#1025](https://github.com/poem-web/poem/pull/1025)

# [0.5.4] 2025-03-24

- Update MSRV to `1.85.0`

# [0.5.3] 2025-01-04

- feat: Implement enable_type_name config method [#924](https://github.com/poem-web/poem/pull/924)

# [0.5.2] 2024-11-20

- Add `ClientConfigBuilder::http2_max_header_list_size` method to set the max size of received header frames.
- Update MSRV to `1.81.0`

# [0.5.1] 2024-09-12

- set the correct `content-type` for `GrpcClient`

# [0.5.0] 2024-09-08

- add support for GRPC compression

# [0.4.2] 2024-07-19

- Fix #840: Grpc build emit package when package is empty [#841](https://github.com/poem-web/poem/pull/841)
- chore: bump prost to 0.13 [#849](https://github.com/poem-web/poem/pull/849)

# [0.4.1] 2024-05-18

- message can span multiple frame [#817](https://github.com/poem-web/poem/pull/817)