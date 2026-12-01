//! Stateful file preparation belongs to the tool layer, in the process that
//! performs effects. Handles keep transaction locks across hooks and approvals.
use crate::{changes, types::OperationError};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};
use tokio_util::sync::CancellationToken;
pub enum EffectResult {
    Json(Value),
    Output(crate::types::ToolOutput),
}
impl EffectResult {
    pub fn json(self) -> Result<Value, OperationError> {
        match self {
            Self::Json(v) => Ok(v),
            Self::Output(out) => Ok(Value::Object(serde_json::Map::from_iter([
                ("output".into(), Value::String(out.output)),
                ("title".into(), Value::String(out.title)),
                ("metadata".into(), out.metadata),
            ]))),
        }
    }
    pub fn output(self) -> Result<crate::types::ToolOutput, OperationError> {
        match self {
            Self::Output(out) => Ok(out),
            Self::Json(v) => {
                serde_json::from_value(v).map_err(|e| OperationError::from(e.to_string()))
            }
        }
    }
    pub fn from_wire(method: &str, value: Value) -> Result<Self, OperationError> {
        if matches!(method, "run" | "commit" | "skill") {
            serde_json::from_value(value)
                .map(Self::Output)
                .map_err(|e| OperationError::from(e.to_string()))
        } else {
            Ok(Self::Json(value))
        }
    }
}
enum FileState {
    Reserved(changes::Reservation),
    Prepared(changes::Plan),
}
impl FileState {
    fn prepared(self) -> Result<changes::Plan, OperationError> {
        match self {
            Self::Prepared(p) => Ok(p),
            _ => Err("File plan is not prepared".into()),
        }
    }
}
struct RemotePlan {
    paths: Vec<std::path::PathBuf>,
    edit: Option<tokio::sync::OwnedMutexGuard<()>>,
}
#[derive(Default)]
pub struct Effects {
    next: AtomicU64,
    plans: Mutex<HashMap<(String, u64), FileState>>,
    remote: Mutex<HashMap<(String, u64), RemotePlan>>,
}
impl Effects {
    pub fn release_remote(&self, session: &str, handle: u64) {
        self.remote
            .lock()
            .unwrap()
            .remove(&(session.into(), handle));
    }
    pub async fn before_remote(
        &self,
        session: &str,
        method: &str,
        args: &Value,
        cancel: &CancellationToken,
    ) -> Result<Option<Box<dyn Send>>, OperationError> {
        if method != "commit" {
            return Ok(None);
        }
        let handle = args["handle"].as_u64().ok_or("Missing file plan")?;
        let plan = self
            .remote
            .lock()
            .unwrap()
            .remove(&(session.into(), handle))
            .ok_or("File plan no longer exists")?;
        let guards = match plan.edit {
            Some(guard) => vec![guard],
            None => changes::coordinate_commit(&plan.paths, cancel).await?,
        };
        Ok(Some(Box::new(guards)))
    }
    pub async fn after_remote(
        &self,
        session: &str,
        method: &str,
        args: &Value,
        value: &Value,
        cancel: &CancellationToken,
    ) -> Result<(), OperationError> {
        if !matches!(method, "paths" | "transform_paths") {
            return Ok(());
        }
        let handle = value["handle"]
            .as_u64()
            .or(args["handle"].as_u64())
            .ok_or("Missing file plan")?;
        let targets: Vec<(std::path::PathBuf, std::path::PathBuf)> =
            serde_json::from_value(value["targets"].clone())
                .map_err(|e| OperationError::from(e.to_string()))?;
        let paths: Vec<_> = targets.into_iter().map(|(_, p)| p).collect();
        let old = self
            .remote
            .lock()
            .unwrap()
            .remove(&(session.into(), handle));
        let edit = if args["name"] == "edit" {
            let path = paths.first().ok_or("Edit needs a target")?;
            match old {
                Some(plan) if plan.paths.first() == Some(path) => plan.edit,
                old => {
                    drop(old);
                    Some(changes::coordinate_edit(path, cancel).await?)
                }
            }
        } else {
            None
        };
        self.remote
            .lock()
            .unwrap()
            .insert((session.into(), handle), RemotePlan { paths, edit });
        Ok(())
    }
    pub fn discard(&self, session: &str, handle: u64) {
        self.plans.lock().unwrap().remove(&(session.into(), handle));
    }
    pub fn end(&self, session: &str) {
        self.plans.lock().unwrap().retain(|(s, _), _| s != session);
        self.remote.lock().unwrap().retain(|(s, _), _| s != session);
        crate::shell::cancel_background_jobs(session);
    }
    pub async fn dispatch(
        &self,
        directory: &str,
        session: &str,
        method: &str,
        args: Value,
        cancel: CancellationToken,
    ) -> Result<EffectResult, OperationError> {
        let name = args["name"].as_str().unwrap_or_default();
        let handle = args["handle"].as_u64().unwrap_or_default();
        let value = match method {
            "paths" => {
                let reservation = changes::reserve(directory, name, &args["args"], &cancel).await?;
                let id = self.next.fetch_add(1, Ordering::Relaxed) + 1;
                let response = json!({"handle":id,"targets":reservation.targets});
                self.plans
                    .lock()
                    .unwrap()
                    .insert((session.into(), id), FileState::Reserved(reservation));
                response
            }
            "prepare" => {
                let id = if handle == 0 {
                    self.next.fetch_add(1, Ordering::Relaxed) + 1
                } else {
                    handle
                };
                let reserved = self.plans.lock().unwrap().remove(&(session.into(), handle));
                let plan = match reserved {
                    Some(FileState::Reserved(r)) => r.prepare(directory, cancel).await?,
                    Some(_) => return Err("File plan already prepared".into()),
                    None if handle == 0 => {
                        changes::prepare_plain(directory, name, &args["args"], cancel).await?
                    }
                    None => return Err("File reservation no longer exists".into()),
                };
                let draft = json!({"handle":id,"changes":if args["includeChanges"]==true{plan.wire_changes()?}else{Value::Null},"paths":plan.paths().collect::<Vec<_>>()});
                self.plans
                    .lock()
                    .unwrap()
                    .insert((session.into(), id), FileState::Prepared(plan));
                draft
            }
            "transform_paths" => {
                let plans = self.plans.lock().unwrap();
                let Some(FileState::Prepared(plan)) = plans.get(&(session.into(), handle)) else {
                    return Err("File plan no longer exists".into());
                };
                plan.transform_targets(directory, name, &args["changes"])?
            }
            "transform" => {
                let mut plan = self
                    .plans
                    .lock()
                    .unwrap()
                    .remove(&(session.into(), handle))
                    .ok_or("File plan no longer exists")?
                    .prepared()?;
                plan.transform(directory, name, &args["changes"], cancel)
                    .await?;
                let draft = json!({"handle":handle,"changes":plan.wire_changes()?,"paths":plan.paths().collect::<Vec<_>>()});
                self.plans
                    .lock()
                    .unwrap()
                    .insert((session.into(), handle), FileState::Prepared(plan));
                draft
            }
            "commit" => {
                let plan = self
                    .plans
                    .lock()
                    .unwrap()
                    .remove(&(session.into(), handle))
                    .ok_or("File plan no longer exists")?
                    .prepared()?;
                return Ok(EffectResult::Output(Arc::new(plan).run(cancel).await?));
            }
            "stop_jobs" => {
                self.end(session);
                Value::Null
            }
            "running_jobs" => json!(crate::shell::running_jobs(session)),

            "discard" => {
                self.discard(session, handle);
                Value::Null
            }
            "run" => {
                return Ok(EffectResult::Output(
                    crate::run_effect(directory, session, name, &args["args"], cancel).await?,
                ))
            }
            "webfetch_hop" => {
                let input: crate::web::Input = crate::decode(&args)?;
                let hop = if let Some(ms) = args["timeoutMs"].as_u64() {
                    let ceiling = crate::web::request_timeout_from_args(&args)?;
                    let timeout = std::time::Duration::from_millis(ms.max(1)).min(ceiling);
                    crate::web::fetch_hop_with_timeout(&input, timeout, cancel).await?
                } else {
                    crate::web::fetch_hop(&input, cancel).await?
                };
                match hop {
                    crate::web::Hop::Done(output) => {
                        let output =
                            crate::output::limit(output, crate::output::directory()).await?;
                        json!({"done": output})
                    }
                    crate::web::Hop::Redirect(url) => json!({"redirect": url}),
                }
            }
            "instruction_resolve_read" | "instruction_resolve" | "instruction" => {
                let directory = directory.to_owned();
                let method_owned = method.to_owned();
                let args = args.clone();
                let result = tokio::task::spawn_blocking(move || {
                    instruction_effect(&directory, &method_owned, &args)
                })
                .await
                .map_err(|e| OperationError::from(e.to_string()))??;
                if method == "instruction" {
                    let text = result
                        .json()?
                        .as_str()
                        .ok_or("Invalid instruction result")?
                        .to_owned();
                    let limited = crate::output::limit(
                        crate::types::ToolOutput {
                            output: text,
                            title: String::new(),
                            metadata: json!({}),
                        },
                        crate::output::directory(),
                    )
                    .await?;
                    return Ok(EffectResult::Json(json!(limited.output)));
                }
                return Ok(result);
            }
            "skill" => {
                let directory = directory.to_owned();
                let paths = serde_json::from_value::<Vec<String>>(args["paths"].clone())
                    .map_err(|e| OperationError::from(e.to_string()))?;
                let skill_name = name.to_owned();
                let loaded = tokio::task::spawn_blocking(move || {
                    crate::skills::load_content(&directory, &paths, &skill_name)
                })
                .await
                .map_err(|e| OperationError::from(e.to_string()))??;
                return Ok(EffectResult::Output(loaded));
            }
            _ => return Err(format!("Unknown tool operation: {method}").into()),
        };
        Ok(EffectResult::Json(value))
    }
}

// Resolve and open in the effect process, so sandbox mounts apply. The final
// open walks the authorized canonical path without following replacement links.
fn instruction_effect(
    directory: &str,
    method: &str,
    args: &Value,
) -> Result<EffectResult, OperationError> {
    let root = std::fs::canonicalize(directory).map_err(|e| e.to_string())?;
    let requested = args["path"].as_str().ok_or("Missing instruction path")?;
    let path = std::fs::canonicalize(crate::resolve_path(directory, requested))
        .map_err(|e| e.to_string())?;
    if !path.starts_with(&root) {
        if method == "instruction_resolve_read" {
            return Ok(EffectResult::Json(Value::Null));
        }
        return Err("Instruction outside workspace".into());
    }
    if method == "instruction_resolve_read" {
        let root_instruction = std::fs::canonicalize(root.join("AGENTS.md")).ok();
        return Ok(EffectResult::Json(json!({
            "root": root,
            "target": path,
            "directory": path.is_dir(),
            "rootInstruction": root_instruction,
        })));
    }
    if method == "instruction_resolve" {
        return Ok(EffectResult::Json(json!(path)));
    }
    if args["expected"].as_str() != path.to_str() {
        return Err("Instruction target changed".into());
    }
    use std::io::Read;
    let mut file = open_instruction(&root, &path)?;
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("Instruction is not a regular file".into());
    }
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(|e| e.to_string())?;
    let display = args["display"].as_str().unwrap_or(requested);
    Ok(EffectResult::Json(json!(format!(
        "Instructions from: {display}\n{text}"
    ))))
}

#[cfg(unix)]
fn open_instruction(
    root: &std::path::Path,
    path: &std::path::Path,
) -> Result<std::fs::File, OperationError> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    let mut file = std::fs::File::open(root).map_err(|e| e.to_string())?;
    let relative = path.strip_prefix(root).map_err(|e| e.to_string())?;
    let components: Vec<_> = relative.components().collect();
    for (i, component) in components.iter().enumerate() {
        let name =
            std::ffi::CString::new(component.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
        let flags = libc::O_RDONLY
            | libc::O_CLOEXEC
            | libc::O_NOFOLLOW
            | libc::O_NONBLOCK
            | if i + 1 < components.len() {
                libc::O_DIRECTORY
            } else {
                0
            };
        let fd = unsafe { libc::openat(file.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().to_string().into());
        }
        file = unsafe { std::fs::File::from_raw_fd(fd) };
    }
    Ok(file)
}

#[cfg(windows)]
fn open_instruction(
    _root: &std::path::Path,
    path: &std::path::Path,
) -> Result<std::fs::File, OperationError> {
    use std::os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    };

    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetFinalPathNameByHandleW(
            handle: std::os::windows::io::RawHandle,
            name: *mut u16,
            capacity: u32,
            flags: u32,
        ) -> u32;
    }

    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|e| e.to_string())?;
    if file
        .metadata()
        .map_err(|e| e.to_string())?
        .file_attributes()
        & FILE_ATTRIBUTE_REPARSE_POINT
        != 0
    {
        return Err("Instruction target changed".into());
    }
    let expected = path.as_os_str().encode_wide().collect::<Vec<_>>();
    let mut actual = vec![0; expected.len() + 1];
    // Verify the opened handle so a replaced junction along the path cannot
    // redirect the read after authorization.
    let len = unsafe {
        GetFinalPathNameByHandleW(
            file.as_raw_handle(),
            actual.as_mut_ptr(),
            actual.len() as u32,
            0,
        )
    } as usize;
    if len != expected.len() || actual.get(..len) != Some(expected.as_slice()) {
        return Err("Instruction target changed".into());
    }
    Ok(file)
}

#[cfg(not(any(unix, windows)))]
fn open_instruction(
    _root: &std::path::Path,
    _path: &std::path::Path,
) -> Result<std::fs::File, OperationError> {
    Err("Instruction discovery requires secure file access".into())
}
