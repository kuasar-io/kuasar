/*
Copyright 2026 The Kuasar Authors.

Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at

http://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
*/

use std::{
    env,
    io::{Read, Seek, SeekFrom, Write},
    os::unix::io::AsRawFd,
};

use containerd_shim::{
    api::Options,
    asynchronous::Shim,
    error::{Error, Result},
    protos::protobuf::Message as ProtobufMessage,
};
use prost::Message;
use prost_types::Any;

#[derive(Clone, PartialEq, Message)]
struct BootstrapParams {
    #[prost(string, tag = "1")]
    instance_id: String,
    #[prost(string, tag = "2")]
    namespace: String,
    #[prost(int32, tag = "3")]
    log_level: i32,
    #[prost(string, tag = "4")]
    containerd_version: String,
    #[prost(string, tag = "5")]
    containerd_ttrpc_address: String,
    #[prost(string, tag = "6")]
    containerd_grpc_address: String,
    #[prost(string, tag = "7")]
    containerd_binary: String,
    #[prost(message, repeated, tag = "8")]
    extensions: Vec<Extension>,
    #[prost(string, optional, tag = "9")]
    socket_dir: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
struct Extension {
    #[prost(message, optional, tag = "1")]
    value: Option<Any>,
}

fn startup_options(data: &[u8]) -> Result<Vec<u8>> {
    if data.is_empty() {
        return Ok(Vec::new());
    }

    if let Ok(params) = BootstrapParams::decode(data) {
        if !params.instance_id.is_empty()
            && !params.namespace.is_empty()
            && !params.containerd_version.is_empty()
        {
            for extension in params.extensions {
                if let Some(value) = extension.value {
                    if value.type_url.rsplit('/').next() == Some("containerd.runc.v1.Options") {
                        Options::parse_from_bytes(&value.value)?;
                        return Ok(value.encode_to_vec());
                    }
                }
            }
            return Ok(Vec::new());
        }
    }

    let options = Any::decode(data)
        .map_err(|e| Error::InvalidArgument(format!("invalid shim startup input: {}", e)))?;
    Options::parse_from_bytes(&options.value)?;
    Ok(data.to_vec())
}

fn prepare_startup() -> Result<()> {
    if env::args_os().last().as_deref() != Some(std::ffi::OsStr::new("start")) {
        return Ok(());
    }

    let mut data = Vec::new();
    std::io::stdin()
        .read_to_end(&mut data)
        .map_err(|err| Error::IoError {
            context: "read shim startup input".to_string(),
            err,
        })?;
    let options = startup_options(&data)?;

    // The upstream spawn helper still reads Any<Options> from stdin. Adapt it
    // before starting Tokio, without changing descriptors in a multithreaded process.
    let mut input = tempfile::tempfile().map_err(|err| Error::IoError {
        context: "create legacy shim startup input".to_string(),
        err,
    })?;
    input
        .write_all(&options)
        .and_then(|_| input.seek(SeekFrom::Start(0)))
        .map_err(|err| Error::IoError {
            context: "write legacy shim startup input".to_string(),
            err,
        })?;
    nix::unistd::dup2(input.as_raw_fd(), 0).map_err(|err| Error::IoError {
        context: "replace legacy shim startup input".to_string(),
        err: std::io::Error::from_raw_os_error(err as i32),
    })?;
    Ok(())
}

pub fn run<T: Shim + Send + Sync + 'static>(runtime_id: &str) {
    let result = prepare_startup().and_then(|_| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|err| Error::IoError {
                context: "create shim runtime".to_string(),
                err,
            })
    });
    match result {
        Ok(runtime) => {
            runtime.block_on(containerd_shim::asynchronous::run::<T>(runtime_id, None));
        }
        Err(err) => {
            eprintln!("{}: {:?}", runtime_id, err);
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(extensions: Vec<Extension>) -> BootstrapParams {
        BootstrapParams {
            instance_id: "test-container".to_string(),
            namespace: "k8s.io".to_string(),
            containerd_version: "v2.4.2".to_string(),
            containerd_ttrpc_address: "/run/containerd/containerd.sock.ttrpc".to_string(),
            extensions,
            ..Default::default()
        }
    }

    fn options() -> Any {
        Any {
            type_url: "containerd.runc.v1.Options".to_string(),
            value: Options {
                shim_cgroup: "test-shim-cgroup".to_string(),
                ..Default::default()
            }
            .write_to_bytes()
            .unwrap(),
        }
    }

    #[test]
    fn bootstrap_without_options_does_not_pass_params_to_legacy_parser() {
        let data = params(Vec::new()).encode_to_vec();
        let legacy =
            containerd_shim::protos::protobuf::well_known_types::any::Any::parse_from_bytes(&data)
                .unwrap();
        assert!(Options::parse_from_bytes(&legacy.value).is_err());
        assert!(startup_options(&data).unwrap().is_empty());
    }

    #[test]
    fn bootstrap_extracts_options_and_ignores_unknown_extensions() {
        let options = options();
        let data = params(vec![
            Extension {
                value: Some(Any {
                    type_url: "example.com/Unknown".to_string(),
                    value: vec![0xff],
                }),
            },
            Extension {
                value: Some(Any {
                    type_url: format!("type.googleapis.com/{}", options.type_url),
                    ..options.clone()
                }),
            },
        ])
        .encode_to_vec();
        let normalized = startup_options(&data).unwrap();
        let legacy =
            containerd_shim::protos::protobuf::well_known_types::any::Any::parse_from_bytes(
                &normalized,
            )
            .unwrap();
        let decoded = Options::parse_from_bytes(&legacy.value).unwrap();
        assert_eq!(decoded.shim_cgroup, "test-shim-cgroup");
    }

    #[test]
    fn legacy_options_and_empty_input_are_preserved() {
        let data = options().encode_to_vec();
        assert_eq!(startup_options(&data).unwrap(), data);
        assert!(startup_options(&[]).unwrap().is_empty());
    }

    #[test]
    fn malformed_input_and_options_are_rejected() {
        assert!(startup_options(&[0xff]).is_err());
        let data = params(vec![Extension {
            value: Some(Any {
                value: vec![0xff],
                ..options()
            }),
        }])
        .encode_to_vec();
        assert!(startup_options(&data).is_err());
    }
}
