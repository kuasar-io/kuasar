/*
Copyright 2022 The Kuasar Authors.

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

use std::{sync::Arc, time::SystemTime};

use async_trait::async_trait;
use containerd_sandbox::api::sandbox::v1::controller_client::ControllerClient as SandboxV2Client;
use containerd_sandbox::{
    api::sandbox::v1,
    spec::{get_sandbox_id, JsonSpec},
};
use containerd_shim::{
    api::{DeleteRequest, KillRequest, WaitRequest},
    error::Result,
    protos::{
        protobuf::MessageField,
        sandbox::{
            sandbox::{ShutdownSandboxRequest, StopSandboxRequest},
            sandbox_ttrpc::Sandbox,
        },
        ttrpc::context::with_timeout,
    },
    publisher::RemotePublisher,
    spawn,
    util::{read_spec, write_str_to_file},
    Config, DeleteResponse, ExitSignal, Shim, StartOpts, TtrpcContext,
};
use log::warn;
use tokio::{
    net::UnixStream,
    sync::{Mutex, RwLock},
};
use tonic::transport::{Endpoint, Uri};
use tower::service_fn;

use crate::{
    data::SandboxData, io::ContainerIoTransport, sandbox::SandboxHandler, task::TaskHandler,
};

const SIGKILL: u32 = 9;
const ORPHAN_CLEANUP_TIMEOUT_NANOS: i64 = 10_000_000_000;

pub struct Service<T> {
    id: String,
    kuasar_server: Box<KuasarServer<T>>,
}

#[async_trait]
impl<Transport> Shim for Service<Transport>
where
    Transport: ContainerIoTransport,
{
    type T = KuasarServer<Transport>;

    async fn new(_runtime_id: &str, id: &str, _namespace: &str, _config: &mut Config) -> Self {
        let exit = Arc::new(ExitSignal::default());
        let sandbox_id = read_spec::<JsonSpec>(".")
            .await
            .ok()
            .and_then(|spec| get_sandbox_id(&spec.annotations).map(str::to_owned))
            .filter(|sandbox_id| !sandbox_id.is_empty() && sandbox_id != id);
        let mut server = KuasarServer::new(sandbox_id.as_deref().unwrap_or(id), exit).await;
        server.external_sandbox = sandbox_id.is_some();
        Self {
            id: id.to_string(),
            kuasar_server: Box::new(server),
        }
    }

    async fn start_shim(&mut self, opts: StartOpts) -> Result<String> {
        let grouping = self.kuasar_server.sandbox.id();
        let address = spawn(opts, &grouping, Vec::new()).await?;
        write_str_to_file("address", &address).await?;
        Ok(address)
    }

    async fn delete_shim(&mut self) -> Result<DeleteResponse> {
        if self.kuasar_server.external_sandbox {
            // The sandbox outlives this task shim, so leave it running but make
            // sure the guest task and its controller resources do not leak.
            self.kuasar_server.cleanup_orphaned_task(&self.id).await;
            return Ok(DeleteResponse {
                exit_status: 137,
                exited_at: MessageField::from(Some(SystemTime::now().into())),
                ..Default::default()
            });
        }
        // If shim process exited unexpectedly, containerd will call shim delete command
        // to clean up sandbox. So shim should call sandboxer for stopping and deleting.
        // Otherwise, nobody will delete this sandbox.
        let ctx = TtrpcContext {
            fd: 0,
            mh: Default::default(),
            metadata: Default::default(),
            timeout_nano: 0,
        };
        let stop_req = StopSandboxRequest {
            sandbox_id: self.kuasar_server.sandbox.id(),
            timeout_secs: 15,
            ..Default::default()
        };
        self.kuasar_server
            .stop_sandbox(&ctx, stop_req)
            .await
            .unwrap_or_else(|e| {
                warn!("failed to call sandboxer to stop: {}", e);
                Default::default()
            });

        let delete_req = ShutdownSandboxRequest {
            sandbox_id: self.kuasar_server.sandbox.id(),
            ..Default::default()
        };
        self.kuasar_server
            .shutdown_sandbox(&ctx, delete_req)
            .await
            .unwrap_or_else(|e| {
                warn!("failed to call sandboxer to delete: {}", e);
                Default::default()
            });

        let resp = DeleteResponse {
            pid: 0,
            exit_status: 137,
            exited_at: MessageField::from(Some(SystemTime::now().into())),
            ..Default::default()
        };
        Ok(resp)
    }

    async fn wait(&mut self) {
        self.kuasar_server.exit.wait().await;
    }

    async fn create_task_service(&self, _publisher: RemotePublisher) -> Self::T {
        *self.kuasar_server.clone()
    }

    type S = KuasarServer<Transport>;

    async fn create_sandbox_service(&self) -> Self::S {
        *self.kuasar_server.clone()
    }
}

#[derive(Clone)]
pub struct KuasarServer<T> {
    pub sandbox: SandboxHandler<T>,
    pub task: TaskHandler,
    pub exit: Arc<ExitSignal>,
    pub external_sandbox: bool,
    /// Guards the shim's task lifecycle: Task.Create holds it for reading while
    /// it is in flight, and Shutdown takes it for writing so the "no containers
    /// left" check and the exit decision cannot interleave with a Create. The
    /// value records that the shim has decided to exit.
    pub lifecycle: Arc<RwLock<bool>>,
}

impl<T: ContainerIoTransport> KuasarServer<T> {
    pub async fn new(id: &str, exit: Arc<ExitSignal>) -> Self {
        let channel = Endpoint::from_static("https://www.kuasar.io")
            .connect_with_connector(service_fn(
                |_: Uri| UnixStream::connect(T::sandboxer_addr()),
            ))
            .await
            .expect("sandboxer should be running");

        Self {
            sandbox: SandboxHandler {
                id: id.to_string(),
                data: Arc::new(Mutex::new(SandboxData {
                    sandbox: containerd_sandbox::types::Sandbox {
                        sandbox_id: id.to_string(),
                        ..Default::default()
                    },
                    ..Default::default()
                })),
                sandbox_v2_cli: SandboxV2Client::new(channel),
                tasks_lock: Arc::new(Mutex::new(())),
            },
            task: TaskHandler {
                task_cli: Arc::new(Mutex::new(None)),
                task_addr: Arc::new(RwLock::new("".to_string())),
            },
            exit,
            external_sandbox: false,
            lifecycle: Arc::new(RwLock::new(false)),
        }
    }

    pub async fn init_task_client(&self, task_addr: &str) -> Result<()> {
        let mut task_guard = self.task.task_cli.lock().await;
        let task_addr = task_addr.strip_prefix("ttrpc+").unwrap_or(task_addr);
        let client = T::new_task_client(task_addr).await?;
        *self.task.task_addr.write().await = task_addr.to_string();
        *task_guard = Some(client);

        Ok(())
    }

    pub async fn ensure_task_client(&self) -> Result<()> {
        if self.task.task_cli.lock().await.is_some() {
            return Ok(());
        }
        // With an external sandbox controller, Task.Create reaches a separate
        // shim that never receives Sandbox.Start.
        let status = self
            .sandbox
            .sandbox_v2_cli
            .clone()
            .status(v1::ControllerStatusRequest {
                sandbox_id: self.sandbox.id(),
                sandboxer: String::new(),
                verbose: false,
            })
            .await
            .map_err(crate::sandbox::grpc_to_ttrpc)?
            .into_inner();
        self.init_task_client(&status.address).await
    }

    /// Best-effort cleanup of a single task whose shim died while the external
    /// sandbox keeps running: kill and delete it in the guest, then drop its
    /// resources from the sandbox controller.
    pub async fn cleanup_orphaned_task(&self, task_id: &str) {
        match self.ensure_task_client().await {
            Ok(()) => {
                let task_cli = self.task.task_cli.lock().await.clone();
                if let Some(task_cli) = task_cli {
                    let ctx = || with_timeout(ORPHAN_CLEANUP_TIMEOUT_NANOS);
                    let kill = KillRequest {
                        id: task_id.to_string(),
                        signal: SIGKILL,
                        all: true,
                        ..Default::default()
                    };
                    if let Err(e) = task_cli.kill(ctx(), &kill).await {
                        warn!("failed to kill orphaned task {}: {}", task_id, e);
                    }
                    let wait = WaitRequest {
                        id: task_id.to_string(),
                        ..Default::default()
                    };
                    if let Err(e) = task_cli.wait(ctx(), &wait).await {
                        warn!("failed to wait for orphaned task {}: {}", task_id, e);
                    }
                    let delete = DeleteRequest {
                        id: task_id.to_string(),
                        ..Default::default()
                    };
                    if let Err(e) = task_cli.delete(ctx(), &delete).await {
                        warn!("failed to delete orphaned task {}: {}", task_id, e);
                    }
                }
            }
            Err(e) => warn!(
                "failed to connect to task server to clean up {}: {}",
                task_id, e
            ),
        }
        if let Err(e) = self.sandbox.purge(task_id, "").await {
            warn!(
                "failed to purge resources of orphaned task {}: {}",
                task_id, e
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{data::ContainerData, io::UdsTransport};
    use containerd_shim::{
        api::{CreateTaskRequest, ShutdownRequest},
        Task,
    };

    fn ctx() -> TtrpcContext {
        TtrpcContext {
            fd: 0,
            mh: Default::default(),
            metadata: Default::default(),
            timeout_nano: 0,
        }
    }

    fn server() -> KuasarServer<UdsTransport> {
        KuasarServer {
            sandbox: SandboxHandler {
                id: "test-sandbox".to_string(),
                data: Arc::new(Mutex::new(SandboxData::default())),
                sandbox_v2_cli: SandboxV2Client::new(
                    Endpoint::from_static("http://127.0.0.1:1").connect_lazy(),
                ),
                tasks_lock: Arc::new(Mutex::new(())),
            },
            task: TaskHandler {
                task_cli: Arc::new(Mutex::new(None)),
                task_addr: Arc::new(RwLock::new(String::new())),
            },
            exit: Arc::new(ExitSignal::default()),
            external_sandbox: true,
            lifecycle: Arc::new(RwLock::new(false)),
        }
    }

    #[tokio::test]
    async fn task_client_normalizes_controller_address_and_preserves_client_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("task.sock");
        let _listener = tokio::net::UnixListener::bind(&path).unwrap();
        let address = format!("unix://{}", path.display());
        let server = server();
        server
            .init_task_client(&format!("ttrpc+{}", address))
            .await
            .unwrap();
        assert_eq!(*server.task.task_addr.read().await, address);
        server.ensure_task_client().await.unwrap();
        let missing = format!("unix://{}", dir.path().join("missing.sock").display());
        assert!(server.init_task_client(&missing).await.is_err());
        assert_eq!(*server.task.task_addr.read().await, address);
        assert!(server.task.task_cli.lock().await.is_some());
    }

    #[tokio::test]
    async fn shutdown_only_exits_an_empty_external_task_shim() {
        for (external, has_container, should_exit) in [
            (true, false, true),
            (true, true, false),
            (false, false, false),
        ] {
            let mut server = server();
            server.external_sandbox = external;
            if has_container {
                server
                    .sandbox
                    .data
                    .lock()
                    .await
                    .add_container_data(ContainerData::new("existing", UdsTransport::default()));
            }
            let ctx = TtrpcContext {
                fd: 0,
                mh: Default::default(),
                metadata: Default::default(),
                timeout_nano: 0,
            };
            Task::shutdown(&server, &ctx, ShutdownRequest::default())
                .await
                .unwrap();
            let exited =
                tokio::time::timeout(std::time::Duration::from_millis(10), server.exit.wait())
                    .await
                    .is_ok();
            assert_eq!(exited, should_exit);
        }
    }

    #[tokio::test]
    async fn shutdown_waits_for_in_flight_create_and_rejects_later_creates() {
        let server = server();
        // Simulate a Create that is in flight but has not yet recorded its container.
        let in_flight_create = server.lifecycle.read().await;
        let shutdown = tokio::spawn({
            let server = server.clone();
            async move { Task::shutdown(&server, &ctx(), ShutdownRequest::default()).await }
        });
        let exited_early =
            tokio::time::timeout(std::time::Duration::from_millis(20), server.exit.wait())
                .await
                .is_ok();
        assert!(
            !exited_early,
            "shutdown must not exit while a create is in flight"
        );

        drop(in_flight_create);
        shutdown.await.unwrap().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), server.exit.wait())
            .await
            .expect("shutdown should exit once no create is in flight");

        let req = CreateTaskRequest {
            id: "late".to_string(),
            ..Default::default()
        };
        assert!(Task::create(&server, &ctx(), req).await.is_err());
        assert!(server.sandbox.data.lock().await.containers.is_empty());
    }
}
