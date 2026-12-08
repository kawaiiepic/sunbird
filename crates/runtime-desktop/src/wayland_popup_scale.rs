//! Keep fractional-scale popup buffers valid during Phoenix's resize.

use std::{
   collections::{HashMap, HashSet},
   ffi::{CStr, c_char, c_void},
   ptr::{self, NonNull},
   sync::{
      LazyLock, Mutex, OnceLock, PoisonError,
      atomic::{AtomicPtr, Ordering},
   },
};

use phoenix_hook::Inline;

#[repr(C)]
union Argument {
   integer: i32,
   object: *mut c_void,
}

type GetClass = unsafe extern "C" fn(*mut c_void) -> *const c_char;
type MarshalFlags = unsafe extern "C" fn(
   *mut c_void, u32, *const c_void, u32, u32, *mut Argument,
) -> *mut c_void;
type Marshal = unsafe extern "C" fn(*mut c_void, u32, *mut Argument);
type Constructor =
   unsafe extern "C" fn(*mut c_void, u32, *mut Argument, *const c_void, u32) -> *mut c_void;

#[derive(Default)]
struct Surfaces {
   xdg: HashMap<usize, usize>,
   popups: HashSet<usize>,
   fractional: HashMap<usize, usize>,
   viewports: HashMap<usize, usize>,
}

static SURFACES: LazyLock<Mutex<Surfaces>> = LazyLock::new(|| Mutex::new(Surfaces::default()));
static GET_CLASS: OnceLock<GetClass> = OnceLock::new();
static CONSTRUCTOR: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
static MARSHAL_FLAGS: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
static MARSHAL: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());

pub(crate) fn install() {
   if std::env::var_os("SUNBIRD_WAYLAND_POPUP_SCALE").as_deref() != Some(std::ffi::OsStr::new("1")) {
      return;
   }

   // SAFETY: the library and symbol names are static C strings. Keep the handle
   // open because both the detour and its trampoline live until process exit.
   let (handle, class) = unsafe {
      let handle = libc::dlopen(c"libwayland-client.so.0".as_ptr(), libc::RTLD_NOW);
      if handle.is_null() {
         return;
      }
      (
         handle,
         libc::dlsym(handle, c"wl_proxy_get_class".as_ptr()),
      )
   };
   let Some(class) = NonNull::new(class) else {
      return;
   };
   // SAFETY: class resolves to libwayland-client's wl_proxy_get_class.
   if GET_CLASS.set(unsafe { std::mem::transmute::<*mut c_void, GetClass>(class.as_ptr()) }).is_err() {
      return;
   }
   // SAFETY: each detour matches the named C ABI and uses its own trampoline.
   let (legacy, flags) = unsafe {
      let legacy = attach(
         handle, c"wl_proxy_marshal_array_constructor_versioned",
         construct as *const (), &CONSTRUCTOR,
      ) && attach(handle, c"wl_proxy_marshal_array", send as *const (), &MARSHAL);
      let flags = attach(
         handle, c"wl_proxy_marshal_array_flags", send_with_flags as *const (), &MARSHAL_FLAGS,
      );
      (legacy, flags)
   };
   log::info!("wayland popup scale: hooks installed legacy={legacy} flags={flags}");
}

unsafe fn attach(
   handle: *mut c_void, name: &CStr, detour: *const (), slot: &'static AtomicPtr<c_void>,
) -> bool {
   // SAFETY: handle is a live libwayland-client handle and name is NUL-terminated.
   let target = NonNull::new(unsafe { libc::dlsym(handle, name.as_ptr()) });
   let (Some(target), Some(detour)) = (target, NonNull::new(detour.cast_mut().cast())) else {
      return false;
   };
   // SAFETY: the caller supplies a matching ABI and the detour uses this slot.
   match unsafe { Inline::attach_into(target, detour, slot) } {
      Ok(_) => true,
      Err(err) => {
         log::warn!("wayland popup scale: {}: {err}", name.to_string_lossy());
         false
      },
   }
}

unsafe extern "C" fn construct(
   proxy: *mut c_void, opcode: u32, args: *mut Argument, interface: *const c_void, version: u32,
) -> *mut c_void {
   // SAFETY: the hook publishes the matching trampoline before calling us.
   let original = unsafe {
      std::mem::transmute::<*mut c_void, Constructor>(CONSTRUCTOR.load(Ordering::Acquire))
   };
   // SAFETY: libwayland supplied the proxy and arguments for this request.
   unsafe {
      marshal_request(proxy, opcode, args, |args| original(proxy, opcode, args, interface, version))
   }
}

unsafe extern "C" fn send(proxy: *mut c_void, opcode: u32, args: *mut Argument) {
   // SAFETY: the hook publishes the matching trampoline before calling us.
   let original = unsafe {
      std::mem::transmute::<*mut c_void, Marshal>(MARSHAL.load(Ordering::Acquire))
   };
   // SAFETY: libwayland supplied the proxy and arguments for this request.
   unsafe {
      marshal_request(proxy, opcode, args, |args| {
         original(proxy, opcode, args);
         ptr::null_mut()
      });
   }
}

unsafe extern "C" fn send_with_flags(
   proxy: *mut c_void,
   opcode: u32,
   interface: *const c_void,
   version: u32,
   flags: u32,
   args: *mut Argument,
) -> *mut c_void {
   // SAFETY: the hook publishes the matching trampoline before calling us.
   let original = unsafe {
      std::mem::transmute::<*mut c_void, MarshalFlags>(MARSHAL_FLAGS.load(Ordering::Acquire))
   };
   // SAFETY: libwayland supplied the proxy and arguments for this request.
   unsafe {
      marshal_request(proxy, opcode, args, |args| {
         original(proxy, opcode, interface, version, flags, args)
      })
   }
}

unsafe fn marshal_request(
   proxy: *mut c_void,
   opcode: u32,
   args: *mut Argument,
   forward: impl FnOnce(*mut Argument) -> *mut c_void,
) -> *mut c_void {
   const DESTROY: u32 = 0;
   const GET_XDG_SURFACE: u32 = 2;
   const GET_POPUP: u32 = 2;
   const GET_FRACTIONAL_SCALE: u32 = 1;
   const GET_VIEWPORT: u32 = 1;
   const SET_BUFFER_SCALE: u32 = 8;

   // SAFETY: Wayland provides a live proxy and a static class name.
   let class = GET_CLASS.get().map_or(&[][..], |get| unsafe {
      CStr::from_ptr(get(proxy)).to_bytes()
   });
   let source = match (class, opcode) {
      (b"xdg_wm_base", GET_XDG_SURFACE)
      | (b"wp_fractional_scale_manager_v1", GET_FRACTIONAL_SCALE)
      | (b"wp_viewporter", GET_VIEWPORT) => {
         // SAFETY: these constructors have signature "no", with the
         // wl_surface proxy in argument 1 after the new ID placeholder.
         unsafe { (*args.add(1)).object as usize }
      },
      _ => 0,
   };
   let key = proxy as usize;
   if matches!(
      (class, opcode),
      (b"xdg_surface" | b"wl_surface" | b"wp_fractional_scale_v1" | b"wp_viewport", DESTROY)
   ) {
      let mut state = SURFACES.lock().unwrap_or_else(PoisonError::into_inner);
      match class {
         b"xdg_surface" => { state.xdg.remove(&key); },
         b"wl_surface" => { state.popups.remove(&key); },
         b"wp_viewport" => { state.viewports.remove(&key); },
         _ => { state.fractional.remove(&key); },
      }
   }

   // A viewport maps pixel buffers back to popup coordinates. Keep buffer
   // scale at 1 so a metadata-only commit can still reuse the preceding
   // fractional-size buffer while Mesa prepares the replacement.
   let mut scale = Argument { integer: 1 };
   let args = if class == b"wl_surface" && opcode == SET_BUFFER_SCALE {
      let state = SURFACES.lock().unwrap_or_else(PoisonError::into_inner);
      if state.popups.contains(&key)
         && state.fractional.values().any(|&surface| surface == key)
         && state.viewports.values().any(|&surface| surface == key)
      {
         // SAFETY: set_buffer_scale has a single signed integer argument.
         let requested = unsafe { (*args).integer };
         if requested == 1 {
            args
         } else {
            log::info!("wayland popup scale: replaced buffer scale {requested} with 1");
            &raw mut scale
         }
      } else {
         args
      }
   } else {
      args
   };
   let created = forward(args);
   if !created.is_null() {
      let mut state = SURFACES.lock().unwrap_or_else(PoisonError::into_inner);
      match (class, opcode) {
         (b"xdg_wm_base", GET_XDG_SURFACE) => { state.xdg.insert(created as usize, source); },
         (b"wp_fractional_scale_manager_v1", GET_FRACTIONAL_SCALE) => {
            state.fractional.insert(created as usize, source);
         },
         (b"wp_viewporter", GET_VIEWPORT) => {
            state.viewports.insert(created as usize, source);
         },
         (b"xdg_surface", GET_POPUP) => {
            if let Some(&surface) = state.xdg.get(&key) {
               state.popups.insert(surface);
            }
         },
         _ => {},
      }
   }
   created
}
