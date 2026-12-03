//! `@backdrop blur` on Linux. Only the compositor can blur what is behind a
//! window, and `KWin` offers it to Wayland clients through
//! `org_kde_kwin_blur_manager`. This binds that global on GPUI's own
//! connection, through a registry on a queue of its own: GPUI's reads fill
//! it and each window draw dispatches what came, so nothing here blocks.
//! It then asks for blur behind the main window's whole surface, which the
//! next commit GPUI makes applies. Other compositors, and `X11`, show the
//! desktop unblurred.

use std::{
   ffi::{
      CStr,
      c_char,
      c_int,
      c_void,
   },
   ptr,
   sync::{
      Mutex,
      MutexGuard,
      OnceLock,
      PoisonError,
      atomic::{
         AtomicBool,
         AtomicPtr,
         AtomicU32,
         Ordering,
      },
   },
};

use crate::gpui_theme::input::Window;

/// `struct wl_message`.
#[repr(C)]
struct Message {
   name:      *const c_char,
   signature: *const c_char,
   types:     *const *const Interface,
}

/// `struct wl_interface`.
#[repr(C)]
struct Interface {
   name:         *const c_char,
   version:      c_int,
   method_count: c_int,
   methods:      *const Message,
   event_count:  c_int,
   events:       *const Message,
}

/// `struct wl_registry_listener`.
#[repr(C)]
struct RegistryListener {
   global: unsafe extern "C" fn(*mut c_void, *mut c_void, u32, *const c_char, u32),
   remove: unsafe extern "C" fn(*mut c_void, *mut c_void, u32),
}

type MarshalFn =
   unsafe extern "C" fn(*mut c_void, u32, *const Interface, u32, u32, *const u64) -> *mut c_void;

/// What this needs from libwayland-client.
struct Wayland {
   create_queue:    unsafe extern "C" fn(*mut c_void) -> *mut c_void,
   create_wrapper:  unsafe extern "C" fn(*mut c_void) -> *mut c_void,
   destroy_wrapper: unsafe extern "C" fn(*mut c_void),
   set_queue:       unsafe extern "C" fn(*mut c_void, *mut c_void),
   get_version:     unsafe extern "C" fn(*mut c_void) -> u32,
   add_listener: unsafe extern "C" fn(*mut c_void, *const RegistryListener, *mut c_void) -> c_int,
   dispatch_queue:  unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int,
   destroy:         unsafe extern "C" fn(*mut c_void),
   marshal:         MarshalFn,
   registry:        *const Interface,
   surface:         *const Interface,
   region:          *const Interface,
}

/// The two KDE interfaces, built once and never freed.
struct Protocol {
   manager: *const Interface,
   blur:    *const Interface,
}

// SAFETY: both hold function pointers and pointers to data that is never
// written after it is built, libwayland's own or leaked here.
unsafe impl Send for Wayland {}
// SAFETY: as above.
unsafe impl Sync for Wayland {}
// SAFETY: as above.
unsafe impl Send for Protocol {}
// SAFETY: as above.
unsafe impl Sync for Protocol {}

struct State {
   /// The queue and registry looking for the manager, null before.
   queue:    *mut c_void,
   registry: *mut c_void,
   /// Window draws that dispatched the registry without finding it.
   waited:   u32,
   /// The bound `org_kde_kwin_blur_manager`, null until bound.
   manager:  *mut c_void,
   /// The surface blurred, with its `org_kde_kwin_blur`.
   blurred:  Option<(usize, *mut c_void)>,
}

// SAFETY: proxies are only used under the lock, and libwayland's requests
// are thread-safe.
unsafe impl Send for State {}

const MARSHAL_DESTROY: u32 = 1;
const DISPLAY_GET_REGISTRY: u32 = 1;
const REGISTRY_BIND: u32 = 0;
const MANAGER_CREATE: u32 = 0;
const MANAGER_UNSET: u32 = 1;
const BLUR_COMMIT: u32 = 0;
const BLUR_SET_REGION: u32 = 1;
const BLUR_RELEASE: u32 = 2;
const MANAGER: &CStr = c"org_kde_kwin_blur_manager";
/// Window draws to wait for the manager before saying there is none, a
/// few seconds' worth.
const WAIT: u32 = 300;

static STATE: Mutex<State> = Mutex::new(State {
   queue:    ptr::null_mut(),
   registry: ptr::null_mut(),
   waited:   0,
   manager:  ptr::null_mut(),
   blurred:  None,
});
/// GPUI's `wl_display`, from the Vulkan surface it created.
static DISPLAY: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
/// The manager's global name and version, once the registry announced it.
static FOUND_NAME: AtomicU32 = AtomicU32::new(0);
static FOUND_VERSION: AtomicU32 = AtomicU32::new(0);

fn state() -> MutexGuard<'static, State> {
   STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Keeps the `wl_display` a Vulkan surface was made on.
pub fn note_display(display: *mut c_void) {
   DISPLAY.store(display, Ordering::Release);
}

/// Blurs behind `window` when `blur`, or stops. Called on every window
/// draw, so it does nothing unless that changes.
pub fn sync(window: Option<Window>, blur: bool) {
   let mut state = state();
   let want = match window {
      Some(Window::Wayland(surface)) if blur => Some(surface),
      Some(Window::X11(_)) if blur => {
         tell_once(
            "theme shader: @backdrop blur needs KWin on Wayland, the desktop shows unblurred",
         );
         None
      },
      _ => None,
   };
   if state.blurred.map(|(surface, _)| surface) == want {
      return;
   }
   let Some(lib) = wayland() else {
      return;
   };
   if let Some((surface, blur)) = state.blurred.take() {
      // SAFETY: a live manager and blur, and the surface they were made for.
      unsafe {
         marshal(lib, state.manager, MANAGER_UNSET, ptr::null(), 0, &[
            surface as u64,
         ]);
         marshal(lib, blur, BLUR_RELEASE, ptr::null(), MARSHAL_DESTROY, &[]);
      }
   }
   let Some(surface) = want else {
      return;
   };
   if state.manager.is_null() {
      // SAFETY: GPUI's display, which lives as long as the process.
      unsafe { find_manager(lib, &mut state) };
      if state.manager.is_null() {
         return;
      }
   }
   let protocol = protocol(lib);
   // SAFETY: a live manager and GPUI's live surface on its connection; the
   // blur takes a null region, which KWin reads as the whole surface.
   unsafe {
      let blur = marshal(lib, state.manager, MANAGER_CREATE, protocol.blur, 0, &[
         0,
         surface as u64,
      ]);
      if blur.is_null() {
         return;
      }
      marshal(lib, blur, BLUR_SET_REGION, ptr::null(), 0, &[0]);
      marshal(lib, blur, BLUR_COMMIT, ptr::null(), 0, &[]);
      state.blurred = Some((surface, blur));
   }
}

fn tell_once(message: &str) {
   static TOLD: AtomicBool = AtomicBool::new(false);
   if !TOLD.swap(true, Ordering::Relaxed) {
      log::info!("{message}");
   }
}

/// Sends request `opcode` on `proxy`, creating an `interface` proxy for a
/// `new_id` among `args`.
///
/// # Safety
///
/// `proxy` is live and `args` match the request's signature.
unsafe fn marshal(
   lib: &Wayland,
   proxy: *mut c_void,
   opcode: u32,
   interface: *const Interface,
   flags: u32,
   args: &[u64],
) -> *mut c_void {
   // A request without arguments still takes a pointer.
   let none = [0_u64];
   let args = if args.is_empty() { &none[..] } else { args };
   // SAFETY: forwarded from the caller.
   unsafe {
      let version = (lib.get_version)(proxy);
      (lib.marshal)(proxy, opcode, interface, version, flags, args.as_ptr())
   }
}

/// Looks for `KWin`'s blur manager on GPUI's connection, binding it once
/// the registry announced it.
///
/// # Safety
///
/// The noted display is GPUI's, live for the rest of the process.
unsafe fn find_manager(lib: &Wayland, state: &mut State) {
   unsafe extern "C" fn global(
      _data: *mut c_void,
      _registry: *mut c_void,
      name: u32,
      interface: *const c_char,
      version: u32,
   ) {
      // SAFETY: libwayland passes the interface's NUL-terminated name.
      if !interface.is_null() && unsafe { CStr::from_ptr(interface) } == MANAGER {
         FOUND_VERSION.store(version, Ordering::Relaxed);
         FOUND_NAME.store(name, Ordering::Release);
      }
   }

   const unsafe extern "C" fn remove(_data: *mut c_void, _registry: *mut c_void, _name: u32) {}

   static LISTENER: RegistryListener = RegistryListener { global, remove };

   let display = DISPLAY.load(Ordering::Acquire);
   if display.is_null() || state.waited > WAIT {
      return;
   }
   // SAFETY: a live display. The registry goes on a queue of its own,
   // which only this dispatches, and its events come with GPUI's reads.
   unsafe {
      if state.registry.is_null() {
         let queue = (lib.create_queue)(display);
         let wrapper = (lib.create_wrapper)(display);
         if queue.is_null() || wrapper.is_null() {
            state.waited = WAIT + 1;
            return;
         }
         (lib.set_queue)(wrapper, queue);
         let registry = marshal(lib, wrapper, DISPLAY_GET_REGISTRY, lib.registry, 0, &[0]);
         (lib.destroy_wrapper)(wrapper);
         if registry.is_null() {
            state.waited = WAIT + 1;
            return;
         }
         (lib.add_listener)(registry, &raw const LISTENER, ptr::null_mut());
         state.queue = queue;
         state.registry = registry;
         return;
      }
      (lib.dispatch_queue)(display, state.queue);
   }
   let name = FOUND_NAME.load(Ordering::Acquire);
   if name == 0 {
      state.waited += 1;
      if state.waited > WAIT {
         log::info!(
            "theme shader: the compositor doesn't offer {}, the desktop shows unblurred",
            MANAGER.to_string_lossy()
         );
      }
      return;
   }
   let version = FOUND_VERSION.load(Ordering::Relaxed).min(1);
   let args = [
      u64::from(name),
      MANAGER.as_ptr() as u64,
      u64::from(version),
      0,
   ];
   // SAFETY: `wl_registry.bind(name, interface, version, id)` on the live
   // registry; the manager stays on its queue, which has nothing to
   // dispatch since the manager has no events. The registry isn't needed
   // after.
   unsafe {
      state.manager = (lib.marshal)(
         state.registry,
         REGISTRY_BIND,
         protocol(lib).manager,
         version,
         0,
         args.as_ptr(),
      );
      (lib.destroy)(state.registry);
   }
   state.registry = ptr::null_mut();
   if state.manager.is_null() {
      state.waited = WAIT + 1;
   } else {
      log::info!("theme shader: the compositor blurs behind the window");
   }
}

/// `found` as the function pointer `F`.
///
/// # Safety
///
/// `F` is the signature of the symbol `found` is.
const unsafe fn as_fn<F: Copy>(found: *mut c_void) -> F {
   const { assert!(size_of::<F>() == size_of::<*mut c_void>()) };
   // SAFETY: forwarded from the caller.
   unsafe { std::mem::transmute_copy::<*mut c_void, F>(&found) }
}

/// libwayland-client's entry points, or `None` when one is missing.
fn wayland() -> Option<&'static Wayland> {
   static WAYLAND: OnceLock<Option<Wayland>> = OnceLock::new();
   WAYLAND
      .get_or_init(|| {
         // SAFETY: Discord already loaded it, and names are NUL-terminated.
         let lib = unsafe { libc::dlopen(c"libwayland-client.so.0".as_ptr(), libc::RTLD_NOW) };
         if lib.is_null() {
            return None;
         }
         let sym = |name: &CStr| {
            // SAFETY: a live handle and a NUL-terminated name.
            let found = unsafe { libc::dlsym(lib, name.as_ptr()) };
            (!found.is_null()).then_some(found)
         };
         // SAFETY: each symbol has the signature of its field, as
         // libwayland-client's headers declare it.
         let loaded = unsafe {
            Some(Wayland {
               create_queue:    as_fn(sym(c"wl_display_create_queue")?),
               create_wrapper:  as_fn(sym(c"wl_proxy_create_wrapper")?),
               destroy_wrapper: as_fn(sym(c"wl_proxy_wrapper_destroy")?),
               set_queue:       as_fn(sym(c"wl_proxy_set_queue")?),
               get_version:     as_fn(sym(c"wl_proxy_get_version")?),
               add_listener:    as_fn(sym(c"wl_proxy_add_listener")?),
               dispatch_queue:  as_fn(sym(c"wl_display_dispatch_queue_pending")?),
               destroy:         as_fn(sym(c"wl_proxy_destroy")?),
               marshal:         as_fn(sym(c"wl_proxy_marshal_array_flags")?),
               registry:        sym(c"wl_registry_interface")?.cast(),
               surface:         sym(c"wl_surface_interface")?.cast(),
               region:          sym(c"wl_region_interface")?.cast(),
            })
         };
         if loaded.is_none() {
            log::info!("theme shader: libwayland-client is older than 1.20, no blur");
         }
         loaded
      })
      .as_ref()
}

/// The KDE blur interfaces, as wayland-scanner would write them.
fn protocol(lib: &Wayland) -> &'static Protocol {
   static PROTOCOL: OnceLock<Protocol> = OnceLock::new();
   PROTOCOL.get_or_init(|| {
      let none: &'static [*const Interface] = Box::leak(Box::new([ptr::null()]));
      let message =
         |name: &'static CStr, signature: &'static CStr, types: &'static [*const Interface]| {
            Message {
               name:      name.as_ptr(),
               signature: signature.as_ptr(),
               types:     types.as_ptr(),
            }
         };
      let blur_methods: &'static [Message] = Box::leak(Box::new([
         message(c"commit", c"", none),
         message(c"set_region", c"?o", Box::leak(Box::new([lib.region]))),
         message(c"release", c"", none),
      ]));
      let blur: &'static Interface = Box::leak(Box::new(Interface {
         name:         c"org_kde_kwin_blur".as_ptr(),
         version:      1,
         method_count: 3,
         methods:      blur_methods.as_ptr(),
         event_count:  0,
         events:       ptr::null(),
      }));
      let manager_methods: &'static [Message] = Box::leak(Box::new([
         message(
            c"create",
            c"no",
            Box::leak(Box::new([ptr::from_ref(blur), lib.surface])),
         ),
         message(c"unset", c"o", Box::leak(Box::new([lib.surface]))),
      ]));
      let manager: &'static Interface = Box::leak(Box::new(Interface {
         name:         MANAGER.as_ptr(),
         version:      1,
         method_count: 2,
         methods:      manager_methods.as_ptr(),
         event_count:  0,
         events:       ptr::null(),
      }));
      Protocol {
         manager: ptr::from_ref(manager),
         blur:    ptr::from_ref(blur),
      }
   })
}
