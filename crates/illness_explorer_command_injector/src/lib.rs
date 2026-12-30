#![cfg(target_os = "windows")]
//! Shell extension COM server backing the "Open with Illness" context menu entry.
//!
//! The DLL is loaded by Explorer through a sparse MSIX package. It exposes an
//! `IExplorerCommand` implementation whose target executable is resolved relative to the
//! DLL's own module path, so no registry or environment lookups are required.

#![allow(unsafe_code)]

use std::{
    os::windows::{ffi::OsStringExt, process::CommandExt},
    path::PathBuf,
    sync::atomic::{AtomicPtr, Ordering},
};

use windows::{
    Win32::{
        Foundation::{
            CLASS_E_CLASSNOTAVAILABLE, E_FAIL, E_INVALIDARG, E_NOTIMPL, E_POINTER, HINSTANCE,
            MAX_PATH,
        },
        System::{
            Com::{CoTaskMemFree, IBindCtx, IClassFactory, IClassFactory_Impl},
            LibraryLoader::GetModuleFileNameW,
            SystemServices::{
                DLL_PROCESS_ATTACH, SFGAO_FILESYSTEM, SFGAO_FOLDER, SFGAO_STREAM,
            },
        },
        UI::Shell::{
            ECF_DEFAULT, ECS_ENABLED, ECS_HIDDEN, IEnumExplorerCommand, IExplorerCommand,
            IExplorerCommand_Impl, IShellItemArray, SHStrDupW, SIGDN_FILESYSPATH,
        },
    },
    core::{BOOL, GUID, HRESULT, HSTRING, Interface, PWSTR, Ref, Result, implement},
};

/// Menu entry label shown in the Explorer context menu.
const MENU_TITLE: &str = "Open with Illness";

/// Executable name resolved next to the install directory that contains this DLL.
const EXECUTABLE_NAME: &str = "illness.exe";

/// `CREATE_NO_WINDOW`: keep the spawned process from allocating a console window.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Maximum UTF-16 code units allocated when resolving this DLL's path.
const MAX_MODULE_PATH_CHARS: usize = 32_768;

/// Cap simultaneous launches from a large Explorer multi-selection.
const MAX_INVOKE_ITEMS: u32 = 16;

static DLL_INSTANCE: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(std::ptr::null_mut());

/// Frees a COM-allocated `PWSTR` with `CoTaskMemFree` on drop.
struct CoTaskMemPwstr(PWSTR);

impl Drop for CoTaskMemPwstr {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CoTaskMemFree(Some(self.0.0.cast())) };
        }
    }
}

#[unsafe(no_mangle)]
extern "system" fn DllMain(
    hinstdll: HINSTANCE,
    fdwreason: u32,
    _lpvreserved: *mut core::ffi::c_void,
) -> BOOL {
    if fdwreason == DLL_PROCESS_ATTACH {
        DLL_INSTANCE.store(hinstdll.0, Ordering::Release);
    }

    BOOL(1)
}

#[implement(IExplorerCommand)]
struct ExplorerCommandInjector;

#[allow(non_snake_case)]
impl IExplorerCommand_Impl for ExplorerCommandInjector_Impl {
    fn GetTitle(&self, _: Ref<IShellItemArray>) -> Result<windows_core::PWSTR> {
        unsafe { SHStrDupW(&HSTRING::from(MENU_TITLE)) }
    }

    fn GetIcon(&self, _: Ref<IShellItemArray>) -> Result<windows_core::PWSTR> {
        let Some(exe_path) = illness_exe_path() else {
            return Err(E_FAIL.into());
        };
        unsafe { SHStrDupW(&HSTRING::from(exe_path)) }
    }

    fn GetToolTip(&self, _: Ref<IShellItemArray>) -> Result<windows_core::PWSTR> {
        Err(E_NOTIMPL.into())
    }

    fn GetCanonicalName(&self) -> Result<windows_core::GUID> {
        Ok(MODULE_ID)
    }

    fn GetState(&self, psiitemarray: Ref<IShellItemArray>, _: BOOL) -> Result<u32> {
        if let Ok(items) = psiitemarray.ok() {
            let count = unsafe { items.GetCount() }.unwrap_or(0);
            if count > 0 {
                let item = unsafe { items.GetItemAt(0)? };
                let attrs = unsafe {
                    item.GetAttributes(SFGAO_FILESYSTEM | SFGAO_FOLDER | SFGAO_STREAM)
                }
                .unwrap_or_default();
                let is_filesystem = (attrs & SFGAO_FILESYSTEM) == SFGAO_FILESYSTEM;
                let is_compressed =
                    (attrs & (SFGAO_FOLDER | SFGAO_STREAM)) == (SFGAO_FOLDER | SFGAO_STREAM);
                if !is_filesystem || is_compressed {
                    return Ok(ECS_HIDDEN.0 as _);
                }
            }
        }
        Ok(ECS_ENABLED.0 as _)
    }

    fn Invoke(&self, psiitemarray: Ref<IShellItemArray>, _: Ref<IBindCtx>) -> Result<()> {
        let Ok(items) = psiitemarray.ok() else {
            return Ok(());
        };
        let Some(exe_path) = illness_exe_path() else {
            return Ok(());
        };

        let count = unsafe { items.GetCount()? }.min(MAX_INVOKE_ITEMS);
        for idx in 0..count {
            let item = unsafe { items.GetItemAt(idx)? };
            let raw_path = CoTaskMemPwstr(unsafe { item.GetDisplayName(SIGDN_FILESYSPATH)? });
            let item_path = unsafe { raw_path.0.to_string()? };
            // A failing spawn is not actionable from the menu; drop the error.
            let _ = std::process::Command::new(&exe_path)
                .arg(&item_path)
                .creation_flags(CREATE_NO_WINDOW)
                .spawn();
        }

        Ok(())
    }

    fn GetFlags(&self) -> Result<u32> {
        Ok(ECF_DEFAULT.0 as _)
    }

    fn EnumSubCommands(&self) -> Result<IEnumExplorerCommand> {
        Err(E_NOTIMPL.into())
    }
}

#[implement(IClassFactory)]
struct ExplorerCommandInjectorFactory;

impl IClassFactory_Impl for ExplorerCommandInjectorFactory_Impl {
    fn CreateInstance(
        &self,
        punkouter: Ref<windows_core::IUnknown>,
        riid: *const windows_core::GUID,
        ppvobject: *mut *mut core::ffi::c_void,
    ) -> Result<()> {
        if ppvobject.is_null() || riid.is_null() {
            return Err(E_POINTER.into());
        }

        unsafe {
            *ppvobject = std::ptr::null_mut();
        }

        if punkouter.is_none() {
            let factory: IExplorerCommand = ExplorerCommandInjector {}.into();
            unsafe { factory.query(riid, ppvobject).ok() }
        } else {
            Err(E_INVALIDARG.into())
        }
    }

    fn LockServer(&self, _: BOOL) -> Result<()> {
        Ok(())
    }
}

/// CLSID registered by the sparse MSIX package manifest.
const MODULE_ID: GUID = GUID::from_u128(0x8c4f2b16_7d3a_4e58_9b71_2f6c9d0a5e43);

#[unsafe(no_mangle)]
extern "system" fn DllGetClassObject(
    class_id: *const GUID,
    iid: *const GUID,
    out: *mut *mut std::ffi::c_void,
) -> HRESULT {
    if out.is_null() || class_id.is_null() || iid.is_null() {
        return E_INVALIDARG;
    }

    unsafe {
        *out = std::ptr::null_mut();
    }
    let class_id = unsafe { *class_id };
    if class_id == MODULE_ID {
        let instance: IClassFactory = ExplorerCommandInjectorFactory {}.into();
        unsafe { instance.query(iid, out) }
    } else {
        CLASS_E_CLASSNOTAVAILABLE
    }
}

/// Directory that contains `illness.exe`, i.e. two levels above the `appx` folder holding
/// this DLL.
fn install_folder() -> Option<PathBuf> {
    let instance = DLL_INSTANCE.load(Ordering::Acquire);
    if instance.is_null() {
        return None;
    }
    let hinstance = HINSTANCE(instance);
    let mut cap = MAX_PATH as usize;
    loop {
        let mut buf = vec![0u16; cap];
        let len = unsafe { GetModuleFileNameW(Some(hinstance.into()), &mut buf) } as usize;
        if len == 0 {
            return None;
        }
        if len < buf.len() {
            let module_path = PathBuf::from(std::ffi::OsString::from_wide(&buf[..len]));
            let install_folder = module_path.parent()?.parent()?;
            return Some(install_folder.to_path_buf());
        }
        if cap >= MAX_MODULE_PATH_CHARS {
            return None;
        }
        cap = (cap * 2).min(MAX_MODULE_PATH_CHARS);
    }
}

/// Absolute path of `illness.exe` next to the install folder.
fn illness_exe_path() -> Option<String> {
    let exe_path = install_folder()?.join(EXECUTABLE_NAME);
    Some(exe_path.to_string_lossy().into_owned())
}
