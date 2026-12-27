//! Pages as macOS Preview draws them, for display only: PDFKit's text is darker and crisper
//! than a plain coverage raster. Editing and verification never read these pixels. Everything
//! unsafe in the PDF worker's page drawing is in this crate; its interface is safe. `None`
//! always means "use the other renderer". PDFKit is loaded on the first page, not at startup.

/// The part of a page to draw, in device pixels from its top-left corner.
#[derive(Clone, Copy, Debug)]
pub struct Area {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
mod system {
    pub struct Document;
    impl Document {
        pub fn open(_: &[u8]) -> Option<Self> {
            None
        }
        pub fn draw(&self, _: usize, _: f64, _: (f64, f64), _: super::Area) -> Option<Vec<u8>> {
            None
        }
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod system {
    use super::Area;
    use std::ffi::{CStr, c_char, c_int, c_void};

    type Id = *mut c_void;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Rect {
        x: f64,
        y: f64,
        w: f64,
        h: f64,
    }

    #[link(name = "objc")]
    unsafe extern "C" {
        fn objc_getClass(name: *const c_char) -> Id;
        fn sel_registerName(name: *const c_char) -> Id;
        fn objc_autoreleasePoolPush() -> *mut c_void;
        fn objc_autoreleasePoolPop(pool: *mut c_void);
        fn objc_msgSend();
        fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
    }
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        static kCGColorSpaceSRGB: Id;
        fn CGColorSpaceCreateWithName(name: Id) -> Id;
        fn CGColorSpaceRelease(space: Id);
        fn CGBitmapContextCreate(
            data: *mut c_void,
            width: usize,
            height: usize,
            bits: usize,
            row: usize,
            space: Id,
            info: u32,
        ) -> Id;
        fn CGContextRelease(context: Id);
        fn CGContextTranslateCTM(context: Id, x: f64, y: f64);
        fn CGContextScaleCTM(context: Id, x: f64, y: f64);
        fn CGContextSetInterpolationQuality(context: Id, quality: c_int);
    }

    const RTLD_LAZY: c_int = 1;
    const NONE_SKIP_LAST: u32 = 5;
    const INTERPOLATION_HIGH: c_int = 3;
    const CROP_BOX: isize = 1;

    /// Sends one Objective-C message; the argument and result types must match the method's.
    macro_rules! send {
        ($to:expr, $name:literal $(, $arg:expr => $ty:ty)* ; $ret:ty) => {{
            let call: unsafe extern "C" fn(Id, Id $(, $ty)*) -> $ret =
                std::mem::transmute(objc_msgSend as *const ());
            call($to, sel_registerName($name.as_ptr()) $(, $arg)*)
        }};
    }

    /// Releases everything PDFKit autoreleased while it is alive.
    struct Pool(*mut c_void);
    impl Pool {
        fn new() -> Self {
            // SAFETY: plain runtime call; popped exactly once, on this thread, in Drop.
            Self(unsafe { objc_autoreleasePoolPush() })
        }
    }
    impl Drop for Pool {
        fn drop(&mut self) {
            // SAFETY: the token came from the matching push and is popped once.
            unsafe { objc_autoreleasePoolPop(self.0) }
        }
    }

    fn class(name: &CStr) -> Option<Id> {
        // SAFETY: a NUL-terminated name; an unknown class is null, not an error.
        let found = unsafe { objc_getClass(name.as_ptr()) };
        (!found.is_null()).then_some(found)
    }

    /// One owned `PDFDocument`, opened from a private copy of the bytes.
    pub struct Document(Id);

    // SAFETY: the object is owned by this value alone and every use goes through `&self` on
    // whichever single thread holds it; PDFKit does not tie documents to a thread.
    unsafe impl Send for Document {}

    impl Drop for Document {
        fn drop(&mut self) {
            let _pool = Pool::new();
            // SAFETY: balances the +1 from alloc/init in `open`.
            unsafe { send!(self.0, c"release"; ()) }
        }
    }

    impl Document {
        pub fn open(bytes: &[u8]) -> Option<Self> {
            // SAFETY: a constant path; a failed load leaves the class lookup below null.
            unsafe {
                dlopen(
                    c"/System/Library/Frameworks/PDFKit.framework/PDFKit".as_ptr(),
                    RTLD_LAZY,
                )
            };
            let (pdf, data) = (class(c"PDFDocument")?, class(c"NSData")?);
            let _pool = Pool::new();
            // SAFETY: documented selectors with their documented types. NSData copies `bytes`.
            unsafe {
                let data = send!(data, c"dataWithBytes:length:", bytes.as_ptr() => *const u8, bytes.len() => usize; Id);
                if data.is_null() {
                    return None;
                }
                let made = send!(send!(pdf, c"alloc"; Id), c"initWithData:", data => Id; Id);
                if made.is_null() {
                    return None;
                }
                let document = Self(made);
                (!send!(document.0, c"isLocked"; bool)).then_some(document)
            }
        }

        /// Opaque RGBA of `area`. `size` is the displayed page size in points according to the
        /// engine: a page PDFKit measures differently is refused, because overlays would not
        /// line up with it.
        pub fn draw(
            &self,
            page: usize,
            scale: f64,
            size: (f64, f64),
            area: Area,
        ) -> Option<Vec<u8>> {
            let (w, h) = (area.w as usize, area.h as usize);
            let row = w.checked_mul(4).filter(|n| *n > 0)?;
            let length = row.checked_mul(h).filter(|n| *n > 0)?;
            let _pool = Pool::new();
            // SAFETY: documented selectors and functions with their documented types. `page` is
            // checked against pageCount. The context is released before `pixels` is returned,
            // and the buffer holds exactly `row * h` bytes.
            unsafe {
                if page >= send!(self.0, c"pageCount"; usize) {
                    return None;
                }
                let sheet = send!(self.0, c"pageAtIndex:", page => usize; Id);
                if sheet.is_null() {
                    return None;
                }
                let bounds = send!(sheet, c"boundsForBox:", CROP_BOX => isize; Rect);
                let turned = send!(sheet, c"rotation"; isize) % 180 != 0;
                let shown = if turned { (bounds.h, bounds.w) } else { (bounds.w, bounds.h) };
                if !((shown.0 - size.0).abs() < 0.1 && (shown.1 - size.1).abs() < 0.1) {
                    return None;
                }
                let mut pixels = Vec::new();
                pixels.try_reserve_exact(length).ok()?;
                pixels.resize(length, 255u8);
                let space = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
                if space.is_null() {
                    return None;
                }
                let context = CGBitmapContextCreate(
                    pixels.as_mut_ptr().cast(),
                    w,
                    h,
                    8,
                    row,
                    space,
                    NONE_SKIP_LAST,
                );
                CGColorSpaceRelease(space);
                if context.is_null() {
                    return None;
                }
                CGContextSetInterpolationQuality(context, INTERPOLATION_HIGH);
                // Quartz counts from the bottom; put the page's top edge on pixel row 0.
                CGContextTranslateCTM(
                    context,
                    -f64::from(area.x),
                    f64::from(area.y) + f64::from(area.h) - shown.1 * scale,
                );
                CGContextScaleCTM(context, scale, scale);
                send!(sheet, c"drawWithBox:toContext:", CROP_BOX => isize, context => Id; ());
                CGContextRelease(context);
                for pixel in pixels.chunks_exact_mut(4) {
                    pixel[3] = 255;
                }
                Some(pixels)
            }
        }
    }
}

pub use system::Document;
