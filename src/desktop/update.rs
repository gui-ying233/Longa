use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{self, Child, Command},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tempfile::{NamedTempFile, TempDir};

const HELPER: &str = "--longa-install-update";
const AFTER_UPDATE: &str = "--longa-after-update";
const STAGE: &str = ".longa-update-";

#[derive(Serialize, Deserialize)]
struct Plan {
    parent: u32,
    executable: PathBuf,
    report: PathBuf,
    version: String,
    port: u16,
    resume: bool,
    #[serde(default)]
    muted: bool,
}

#[derive(Serialize, Deserialize)]
pub struct Report {
    pub version: String,
    pub error: Option<String>,
}

pub struct Restart {
    pub stage: PathBuf,
    pub port: u16,
    pub resume: bool,
    pub muted: bool,
}

pub struct Launch {
    child: Child,
    stage: Option<TempDir>,
}

impl Launch {
    pub fn detach(mut self) {
        if let Some(stage) = self.stage.take() {
            let _ = stage.keep();
        }
    }
}

impl Drop for Launch {
    fn drop(&mut self) {
        if self.stage.is_some() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

pub fn installed_executable() -> Result<PathBuf> {
    let executable = env::current_exe().context("无法定位当前 Longa")?;
    platform::verify_installation(&executable)?;
    Ok(executable)
}

pub fn launch(
    executable: PathBuf,
    package: &Path,
    report: PathBuf,
    version: String,
    port: u16,
    playback: impl FnOnce() -> (bool, bool),
) -> Result<Launch> {
    let mut plan = Plan {
        parent: process::id(),
        executable,
        report,
        version,
        port,
        resume: false,
        muted: false,
    };
    let stage = tempfile::Builder::new()
        .prefix(STAGE)
        .tempdir_in(platform::staging_root(&plan.executable)?)
        .context("无法创建更新目录，请检查应用所在位置的写入权限")?;
    let helper = platform::prepare(stage.path(), &plan, package)?;
    (plan.resume, plan.muted) = playback();
    serde_json::to_writer(fs::File::create(stage.path().join("plan.json"))?, &plan)?;
    let mut command = Command::new(helper);
    platform::background(&mut command);
    let child = command
        .arg(HELPER)
        .arg(stage.path())
        .spawn()
        .context("无法启动更新程序")?;
    Ok(Launch {
        child,
        stage: Some(stage),
    })
}

pub fn helper() -> Result<bool> {
    let mut args = env::args_os().skip(1);
    if args.next().as_deref() != Some(HELPER.as_ref()) {
        return Ok(false);
    }
    let stage = PathBuf::from(args.next().context("缺少更新目录")?);
    let plan = plan(&stage)?;
    platform::verify_installation(&plan.executable)?;
    if let Err(error) = platform::wait_for_parent(plan.parent) {
        save_report(&plan, Some(&error));
        return Err(error);
    }
    let applied = platform::apply(&stage, &plan);
    save_report(&plan, applied.as_ref().err());
    if let Err(error) = platform::restart(&stage, &plan) {
        if applied.is_ok() {
            platform::rollback(&stage, &plan)?;
            save_report(&plan, Some(&error));
            platform::restart(&stage, &plan)?;
        } else {
            return Err(error);
        }
    }
    Ok(true)
}

fn save_report(plan: &Plan, error: Option<&anyhow::Error>) {
    let result = (|| {
        let directory = plan.report.parent().context("缺少更新记录目录")?;
        let mut file = NamedTempFile::new_in(directory)?;
        serde_json::to_writer(
            &mut file,
            &Report {
                version: plan.version.clone(),
                error: error.map(|error| format!("{error:#}")),
            },
        )?;
        file.persist(&plan.report)?;
        Ok::<(), anyhow::Error>(())
    })();
    if let Err(error) = result {
        eprintln!("Longa: 无法保存更新结果：{error:#}");
    }
}

fn plan(stage: &Path) -> Result<Plan> {
    ensure!(
        stage.is_absolute()
            && stage
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(STAGE)),
        "更新目录无效"
    );
    let plan: Plan = serde_json::from_reader(fs::File::open(stage.join("plan.json"))?)?;
    ensure!(
        plan.parent > 1 && plan.executable.is_absolute(),
        "更新计划无效"
    );
    Ok(plan)
}

pub fn report(path: &Path) -> Option<Report> {
    serde_json::from_reader(fs::File::open(path).ok()?).ok()
}

pub fn restarted() -> Option<Restart> {
    let mut args = env::args_os().skip(1);
    args.find(|arg| arg == AFTER_UPDATE)?;
    let stage = PathBuf::from(args.next()?);
    let plan = plan(&stage).ok()?;
    if plan.executable.canonicalize().ok()? != env::current_exe().and_then(fs::canonicalize).ok()? {
        return None;
    }
    Some(Restart {
        stage,
        port: plan.port,
        resume: plan.resume,
        muted: plan.muted,
    })
}

pub fn cleanup(stage: &Path) {
    for _ in 0..6 {
        if fs::remove_dir_all(stage).is_ok() || !stage.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(500));
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use std::{
        ffi::CString,
        mem::MaybeUninit,
        os::{
            fd::{AsRawFd, FromRawFd, OwnedFd},
            unix::ffi::OsStrExt,
        },
    };

    fn bundle(executable: &Path) -> Result<&Path> {
        let path = executable
            .ancestors()
            .nth(3)
            .context("无法定位 Longa 应用包")?;
        ensure!(
            path.extension().is_some_and(|ext| ext == "app"),
            "请从已安装的 Longa.app 更新"
        );
        Ok(path)
    }

    fn plist(app: &Path, key: &str) -> Result<String> {
        let output = Command::new("/usr/libexec/PlistBuddy")
            .args(["-c", &format!("Print :{key}")])
            .arg(app.join("Contents/Info.plist"))
            .output()?;
        ensure!(output.status.success(), "无法读取 Longa 应用包信息");
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    pub fn verify_installation(executable: &Path) -> Result<()> {
        verify_bundle(bundle(executable)?)
    }

    fn verify_bundle(app: &Path) -> Result<()> {
        ensure!(
            plist(app, "CFBundleIdentifier")? == "io.github.gui-ying233.Longa",
            "应用包标识与 Longa 不匹配"
        );
        Ok(())
    }

    pub fn staging_root(executable: &Path) -> Result<PathBuf> {
        Ok(bundle(executable)?
            .parent()
            .context("无法定位应用安装目录")?
            .to_owned())
    }

    pub fn prepare(stage: &Path, plan: &Plan, package: &Path) -> Result<PathBuf> {
        let mount = stage.join("volume");
        let next = stage.join("Longa.app");
        fs::create_dir(&mount)?;
        run(
            Command::new("/usr/bin/hdiutil")
                .args([
                    "attach",
                    "-quiet",
                    "-nobrowse",
                    "-noautoopen",
                    "-readonly",
                    "-mountpoint",
                ])
                .arg(&mount)
                .arg(package),
            "无法打开更新映像",
        )?;
        let result = (|| {
            let candidate = mount.join("Longa.app");
            verify_bundle(&candidate)?;
            ensure!(
                plist(&candidate, "CFBundleShortVersionString")? == plan.version,
                "安装包版本与发布信息不匹配"
            );
            run(
                Command::new("/usr/bin/ditto").arg(candidate).arg(&next),
                "无法复制新应用",
            )?;
            run(
                Command::new("/usr/bin/codesign")
                    .args(["--verify", "--deep", "--strict"])
                    .arg(next),
                "新版应用签名校验失败",
            )
        })();
        let detached = run(
            Command::new("/usr/bin/hdiutil")
                .args(["detach", "-quiet"])
                .arg(&mount),
            "无法卸载更新映像",
        )
        .or_else(|_| {
            run(
                Command::new("/usr/bin/hdiutil")
                    .args(["detach", "-quiet", "-force"])
                    .arg(&mount),
                "无法卸载更新映像",
            )
        });
        result?;
        detached?;
        Ok(plan.executable.clone())
    }

    pub fn wait_for_parent(pid: u32) -> Result<()> {
        let fd = unsafe { libc::kqueue() };
        if fd < 0 {
            return Err(std::io::Error::last_os_error()).context("无法监测 Longa 进程");
        }
        let queue = unsafe { OwnedFd::from_raw_fd(fd) };
        let process = libc::kevent {
            ident: pid as _,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        let timeout = libc::timespec {
            tv_sec: 45,
            tv_nsec: 0,
        };
        let mut event = MaybeUninit::<libc::kevent>::uninit();
        let count = unsafe {
            libc::kevent(
                queue.as_raw_fd(),
                &process,
                1,
                event.as_mut_ptr(),
                1,
                &timeout,
            )
        };
        if count < 0 {
            return exit_event_error(std::io::Error::last_os_error());
        }
        ensure!(count != 0, "等待 Longa 退出超时");
        let event = unsafe { event.assume_init() };
        if event.flags & libc::EV_ERROR != 0 {
            return exit_event_error(std::io::Error::from_raw_os_error(event.data as i32));
        }
        ensure!(event.fflags & libc::NOTE_EXIT != 0, "无法确认 Longa 已退出");
        Ok(())
    }

    fn exit_event_error(error: std::io::Error) -> Result<()> {
        // A process that exited before registration is already safe to replace.
        if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(())
        } else {
            Err(error).context("无法等待 Longa 退出")
        }
    }

    pub fn apply(stage: &Path, plan: &Plan) -> Result<()> {
        swap(stage, plan)
    }

    pub fn rollback(stage: &Path, plan: &Plan) -> Result<()> {
        swap(stage, plan)
    }

    fn swap(stage: &Path, plan: &Plan) -> Result<()> {
        let installed = CString::new(bundle(&plan.executable)?.as_os_str().as_bytes())?;
        let staged = CString::new(stage.join("Longa.app").as_os_str().as_bytes())?;
        if unsafe { libc::renamex_np(installed.as_ptr(), staged.as_ptr(), libc::RENAME_SWAP) } != 0
        {
            return Err(std::io::Error::last_os_error()).context("无法替换 Longa 应用包");
        }
        Ok(())
    }

    pub fn restart(stage: &Path, plan: &Plan) -> Result<()> {
        let mut command = Command::new("/usr/bin/open");
        command
            .args(["-n", "-a"])
            .arg(bundle(&plan.executable)?)
            .arg("--args");
        command.arg(AFTER_UPDATE).arg(stage);
        run(&mut command, "无法重启 Longa")
    }

    pub fn background(_: &mut Command) {}

    fn run(command: &mut Command, summary: &str) -> Result<()> {
        let output = command.output().with_context(|| summary.to_owned())?;
        ensure!(output.status.success(), "{summary}（{}）", output.status);
        Ok(())
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::{ffi::OsString, os::windows::process::CommandExt};
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0},
        System::Threading::{
            CREATE_NO_WINDOW, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        },
    };

    const INSTALLER: &str = "Longa-update-installer.exe";

    fn install_directory(path: &Path) -> Result<&Path> {
        path.parent().context("无法定位 Longa 安装目录")
    }

    pub fn verify_installation(executable: &Path) -> Result<()> {
        ensure!(
            executable
                .file_name()
                .is_some_and(|name| name.eq_ignore_ascii_case("Longa.exe"))
                && install_directory(executable)?
                    .join("uninstall.exe")
                    .is_file(),
            "请从已安装的 Longa 更新"
        );
        Ok(())
    }

    pub fn staging_root(_: &Path) -> Result<PathBuf> {
        Ok(env::temp_dir())
    }

    pub fn prepare(stage: &Path, plan: &Plan, package: &Path) -> Result<PathBuf> {
        let helper = stage.join("longa-update.exe");
        fs::copy(package, stage.join(INSTALLER))?;
        fs::copy(&plan.executable, &helper)?;
        fs::copy(&plan.executable, stage.join("previous.exe"))?;
        Ok(helper)
    }

    pub fn background(command: &mut Command) {
        command.creation_flags(CREATE_NO_WINDOW);
    }

    pub fn wait_for_parent(pid: u32) -> Result<()> {
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        if handle.is_null() {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
                return Ok(());
            }
            return Err(error).context("无法等待 Longa 退出");
        }
        let status = unsafe { WaitForSingleObject(handle, 45_000) };
        unsafe { CloseHandle(handle) };
        ensure!(status == WAIT_OBJECT_0, "等待 Longa 退出失败");
        Ok(())
    }

    pub fn apply(stage: &Path, plan: &Plan) -> Result<()> {
        let mut directory = OsString::from("/D=");
        directory.push(install_directory(&plan.executable)?);
        // NSIS expects /D= to be unquoted and at the very end of the command line.
        let result = Command::new(stage.join(INSTALLER))
            .args(["/S", "/NS"])
            .raw_arg(directory)
            .status()
            .context("无法启动 Windows 安装程序")
            .and_then(|status| {
                ensure!(status.success(), "Windows 安装失败（{status}）");
                ensure!(plan.executable.is_file(), "安装程序未生成 Longa");
                Ok(())
            });
        if result.is_err() {
            rollback(stage, plan)?;
        }
        result
    }

    pub fn rollback(stage: &Path, plan: &Plan) -> Result<()> {
        fs::copy(stage.join("previous.exe"), &plan.executable).context("无法恢复更新前的 Longa")?;
        Ok(())
    }

    pub fn restart(stage: &Path, plan: &Plan) -> Result<()> {
        let mut command = Command::new(&plan.executable);
        background(&mut command);
        command.arg(AFTER_UPDATE).arg(stage);
        command.spawn().context("无法重启 Longa")?;
        Ok(())
    }
}
