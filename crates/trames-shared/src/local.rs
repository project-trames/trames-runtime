// SPDX-License-Identifier: GPL-3.0-or-later
//! Synchronous execution-local bindings. Restore the task's scopes on every
//! entry, and drop them before handing the stack back to the scheduler.
#[cfg(any(feature = "hosted", test))]
extern crate std;
#[cfg(any(feature = "hosted", test))]
pub use self::std::thread_local;

#[cfg(not(any(feature = "hosted", test)))]
#[macro_export]
macro_rules! thread_local {
    () => {};
    ($(#[$a:meta])* $vis:vis static $name:ident : $ty:ty = const $init:block; $($rest:tt)*) => {
        $crate::thread_local! { $(#[$a])* $vis static $name: $ty = (const $init); $($rest)* }
    };
    ($(#[$a:meta])* $vis:vis static $name:ident : $ty:ty = $init:expr; $($rest:tt)*) => {
        $(#[$a])*
        $vis static $name: $crate::local::Key<$ty> = {
            #[unsafe(link_section = "trames_locals")]
            static CELL: $crate::local::Storage<$ty> = $crate::local::Storage::zero();
            let init: fn() -> $ty = || $init;
            // SAFETY: CELL is the typed zero slot in the linker's first bank.
            unsafe { $crate::local::Key::new(&CELL, init) }
        };
        $crate::thread_local! { $($rest)* }
    };
}

#[cfg(not(any(feature = "hosted", test)))]
pub use guest::{retire, AccessError, Key, Storage};

#[cfg(not(any(feature = "hosted", test)))]
mod guest {
    use core::{
        cell::{Cell, RefCell, UnsafeCell},
        mem::{needs_drop, MaybeUninit},
        ptr,
    };

    // Every slot address is relative to the same linker layout. Boot reserves
    // and zeroes one equally aligned bank per execution CPU. Only privileged
    // code supplies the current index. User TLS registers remain untouched.
    unsafe extern "Rust" {
        static __trames_local_begin: u8;
        static __trames_local_next: u8;
        static __trames_local_end: u8;
        // Must identify a reserved bank exclusively owned by this CPU until
        // the entry stack unwinds. Never an untrusted user-supplied index.
        fn trames_guest_cpu() -> usize;
    }

    #[derive(Debug)]
    pub struct AccessError;

    // Only zero-valid fields can be added to the initial storage. The value
    // becomes accessible only after its initializer completes on this CPU.
    #[repr(C)]
    struct Link {
        next: Cell<*const Link>,
        drop_value: Cell<Option<unsafe fn(*const Link)>>,
    }
    #[repr(C)]
    struct Slot<T> {
        link: Link,
        state: Cell<u8>,
        value: UnsafeCell<MaybeUninit<T>>,
    }
    const EMPTY: u8 = 0;
    const STARTING: u8 = 1;
    const READY: u8 = 2;

    #[repr(transparent)]
    pub struct Storage<T>(UnsafeCell<MaybeUninit<Slot<T>>>);
    // SAFETY: the wrapper exposes no value. Key access below uses only the
    // caller's private bank. The image never migrates an active Rust stack.
    unsafe impl<T> Sync for Storage<T> {}
    impl<T> Storage<T> {
        pub const fn zero() -> Self {
            Self(UnsafeCell::new(MaybeUninit::zeroed()))
        }

        #[inline]
        fn here(&'static self, cpu: usize) -> &'static Slot<T> {
            let base = ptr::addr_of!(__trames_local_begin).addr();
            let stride = ptr::addr_of!(__trames_local_next).addr() - base;
            let end = ptr::addr_of!(__trames_local_end).addr();
            let addr = self.0.get().expose_provenance();
            // Key construction proves the template position. The linker
            // reserves the complete stride for every boot CPU.
            debug_assert!(addr >= base && addr + size_of::<Slot<T>>() <= base + stride);
            let at = addr + cpu * stride;
            debug_assert!(at <= end - size_of::<Slot<T>>());
            // SAFETY: the linker guarantees alignment of every replica and
            // the boot loader initializes all bytes to zero. This is raw
            // supervisor memory. There is no allocation spanning two banks.
            unsafe { &*ptr::with_exposed_provenance::<Slot<T>>(at) }
        }
    }

    // HEAD stores the destructor list in its own Link. Its state is EMPTY
    // throughout the life of a CPU and READY once retirement has started.
    #[unsafe(link_section = "trames_locals")]
    static HEAD: Storage<()> = Storage::zero();

    pub struct Key<T: 'static> {
        cell: &'static Storage<T>,
        init: fn() -> T,
    }
    struct Starting<'a>(&'a Cell<u8>);
    impl Drop for Starting<'_> {
        fn drop(&mut self) {
            if self.0.get() == STARTING {
                self.0.set(EMPTY);
            }
        }
    }
    unsafe fn destroy<T>(link: *const Link) {
        // SAFETY: Link is the first field of the repr(C) slot. Only initialized
        // values enter the list, and retirement drains each link exactly once.
        let slot = unsafe { &*link.cast::<Slot<T>>() };
        slot.state.set(EMPTY);
        unsafe { (*slot.value.get()).assume_init_drop() };
    }

    impl<T: 'static> Key<T> {
        /// # Safety
        /// The cell must be a dedicated zero-initialized static in the
        /// trames_locals input section. Use the thread_local! macro.
        pub const unsafe fn new(cell: &'static Storage<T>, init: fn() -> T) -> Self {
            Self { cell, init }
        }
        #[cold]
        #[inline(never)]
        fn initialize(&self, slot: &Slot<T>, head: &Slot<()>) -> Result<(), AccessError> {
            if slot.state.get() != EMPTY {
                return Err(AccessError);
            }
            slot.state.set(STARTING);
            let _guard = Starting(&slot.state);
            let value = (self.init)();
            // SAFETY: this CPU owns the slot. Recursive access sees STARTING.
            unsafe { (*slot.value.get()).write(value) };
            if needs_drop::<T>() {
                slot.link.drop_value.set(Some(destroy::<T>));
                slot.link.next.set(head.link.next.replace(&slot.link));
            }
            slot.state.set(READY);
            Ok(())
        }
        #[inline]
        pub fn try_with<R>(&'static self, f: impl FnOnce(&T) -> R) -> Result<R, AccessError> {
            // SAFETY: the linked entry code supplies a privileged CPU index.
            let cpu = unsafe { trames_guest_cpu() };
            let head = HEAD.here(cpu);
            if head.state.get() != EMPTY {
                return Err(AccessError);
            }
            let slot = self.cell.here(cpu);
            if slot.state.get() != READY {
                self.initialize(slot, head)?;
            }
            // SAFETY: no value is replaced while a closure runs. The lifetime
            // of this reference cannot escape the higher-ranked callback.
            Ok(f(unsafe { (*slot.value.get()).assume_init_ref() }))
        }
        #[inline]
        pub fn with<R>(&'static self, f: impl FnOnce(&T) -> R) -> R {
            self.try_with(f)
                .expect("recursive initialization or retired execution slot")
        }
    }
    impl<T: Copy + 'static> Key<Cell<T>> {
        #[inline]
        pub fn get(&'static self) -> T {
            self.with(Cell::get)
        }
    }
    impl<T: 'static> Key<Cell<T>> {
        #[inline]
        pub fn set(&'static self, value: T) {
            self.with(|v| v.set(value));
        }
    }
    impl<T: 'static> Key<RefCell<T>> {
        pub fn with_borrow_mut<R>(&'static self, f: impl FnOnce(&mut T) -> R) -> R {
            self.with(|v| f(&mut *v.borrow_mut()))
        }
    }
    impl<T: Default + 'static> Key<RefCell<T>> {
        pub fn take(&'static self) -> T {
            self.with(RefCell::take)
        }
    }

    /// Release execution-local bindings in reverse initialization order.
    ///
    /// # Safety
    /// Only the owning CPU may call this on final retirement, after all
    /// scopes have returned and while their resource providers still run.
    pub unsafe fn retire() {
        // SAFETY: called by the retiring CPU before it loses local state.
        let head = HEAD.here(unsafe { trames_guest_cpu() });
        head.state.set(READY);
        while !head.link.next.get().is_null() {
            // SAFETY: each resident link remains valid after its value drops.
            let link = unsafe { &*head.link.next.get() };
            head.link.next.set(link.next.get());
            unsafe { link.drop_value.take().unwrap()(link) };
        }
    }
}
