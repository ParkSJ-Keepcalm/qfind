use std::ffi::c_void;
use std::ptr::{null, null_mut};
use windows_sys::core::{GUID, HRESULT};
use windows_sys::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};

const FACTORY_CLASS: GUID = GUID::from_u128(0xcacaf262_9370_4615_a13b_9f5539da4c0a);
const FACTORY_IID: GUID = GUID::from_u128(0xec5ec8a9_c395_4314_9c77_54d7a935ff70);
const BGRA: GUID = GUID::from_u128(0x6fddc324_4e03_4bfe_b185_3d77768dc90f);
const FANT: u32 = 3;
const MAX_SOURCE_PIXELS: u64 = 12_500_000;

pub struct Bitmap {
    pub width: u32,
    pub height: u32,
    pub source_size: (u32, u32),
    pub pixels: Vec<u8>,
}

#[derive(Debug)]
pub enum Error {
    TooLarge,
    Decode,
}

pub fn fit((width, height): (u32, u32), (max_w, max_h): (u32, u32)) -> (u32, u32) {
    let w = width.min(max_w).max(1);
    let h = height.min(max_h).max(1);
    if u64::from(w) * u64::from(height) <= u64::from(h) * u64::from(width) {
        (w, (u64::from(height) * u64::from(w) / u64::from(width)).max(1) as u32)
    } else {
        ((u64::from(width) * u64::from(h) / u64::from(height)).max(1) as u32, h)
    }
}

pub fn decode(bytes: &mut [u8], (max_w, max_h): (u32, u32)) -> Result<Bitmap, Error> {
    unsafe {
        ok(CoInitializeEx(null(), COINIT_MULTITHREADED as u32))?;
        let _apartment = Apartment;
        let factory =
            Com::new(|out| CoCreateInstance(&FACTORY_CLASS, null_mut(), CLSCTX_INPROC_SERVER, &FACTORY_IID, out))?;
        let f = factory.table::<Factory>();
        let stream = Com::new(|out| (f.stream)(factory.0, out))?;
        ok((stream.table::<Stream>().memory)(
            stream.0,
            bytes.as_mut_ptr(),
            bytes.len() as u32,
        ))?;
        // WIC gets a bounded stream over the bytes already read through the checked handle.
        let decoder = Com::new(|out| (f.decoder)(factory.0, stream.0, null(), 0, out))?;
        let frame = Com::new(|out| (decoder.table::<Decoder>().frame)(decoder.0, 0, out))?;
        let (mut width, mut height) = (0, 0);
        ok((frame.table::<Source>().size)(frame.0, &mut width, &mut height))?;
        if width == 0 || height == 0 {
            return Err(Error::Decode);
        }
        if u64::from(width) * u64::from(height) > MAX_SOURCE_PIXELS {
            return Err(Error::TooLarge);
        }
        let (w, h) = fit((width, height), (max_w.min(960), max_h.min(1200)));
        let scaler;
        let mut source = frame.0;
        if (w, h) != (width, height) {
            scaler = Com::new(|out| (f.scaler)(factory.0, out))?;
            ok((scaler.table::<Scaler>().init)(scaler.0, source, w, h, FANT))?;
            source = scaler.0;
        }
        let converter = Com::new(|out| (f.converter)(factory.0, out))?;
        ok((converter.table::<Converter>().init)(
            converter.0,
            source,
            &BGRA,
            0,
            null_mut(),
            0.0,
            0,
        ))?;
        let mut pixels = vec![0; (w * h * 4) as usize];
        ok((converter.table::<Source>().copy)(
            converter.0,
            null(),
            w * 4,
            pixels.len() as u32,
            pixels.as_mut_ptr(),
        ))?;
        for pixel in pixels.chunks_exact_mut(4) {
            let alpha = u16::from(pixel[3]);
            if alpha < 255 {
                for channel in &mut pixel[..3] {
                    *channel = (255 - ((255 - u16::from(*channel)) * alpha + 127) / 255) as u8;
                }
            }
        }
        Ok(Bitmap {
            width: w,
            height: h,
            source_size: (width, height),
            pixels,
        })
    }
}

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}

fn ok(hr: HRESULT) -> Result<(), Error> {
    if hr < 0 {
        Err(Error::Decode)
    } else {
        Ok(())
    }
}

type Ptr = *mut c_void;
type Out = *mut Ptr;
type Create = unsafe extern "system" fn(Ptr, Out) -> HRESULT;

struct Com(Ptr);
impl Com {
    fn new(make: impl FnOnce(Out) -> HRESULT) -> Result<Self, Error> {
        let mut out = null_mut();
        ok(make(&mut out))?;
        if out.is_null() {
            Err(Error::Decode)
        } else {
            Ok(Self(out))
        }
    }

    unsafe fn table<T>(&self) -> &T {
        &**self.0.cast::<*const T>()
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        unsafe { (self.table::<Unknown>().release)(self.0) };
    }
}

// Vtable prefixes from wincodec.h. The reserved slots are unused inherited or intervening methods.
#[repr(C)]
struct Unknown {
    reserved: [usize; 2],
    release: unsafe extern "system" fn(Ptr) -> u32,
}

#[repr(C)]
struct Factory {
    before_decoder: [usize; 4],
    decoder: unsafe extern "system" fn(Ptr, Ptr, *const GUID, u32, Out) -> HRESULT,
    before_converter: [usize; 5],
    converter: Create,
    scaler: Create,
    before_stream: [usize; 2],
    stream: Create,
}

#[repr(C)]
struct Stream {
    reserved: [usize; 16],
    memory: unsafe extern "system" fn(Ptr, *mut u8, u32) -> HRESULT,
}

#[repr(C)]
struct Decoder {
    reserved: [usize; 13],
    frame: unsafe extern "system" fn(Ptr, u32, Out) -> HRESULT,
}

#[repr(C)]
struct Source {
    unknown: Unknown,
    size: unsafe extern "system" fn(Ptr, *mut u32, *mut u32) -> HRESULT,
    reserved: [usize; 3],
    copy: unsafe extern "system" fn(Ptr, *const c_void, u32, u32, *mut u8) -> HRESULT,
}

#[repr(C)]
struct Scaler {
    source: Source,
    init: unsafe extern "system" fn(Ptr, Ptr, u32, u32, u32) -> HRESULT,
}

#[repr(C)]
struct Converter {
    source: Source,
    init: unsafe extern "system" fn(Ptr, Ptr, *const GUID, u32, Ptr, f64, u32) -> HRESULT,
}

#[test]
fn wic_decodes_and_scales_a_bmp() {
    let mut bmp = [0u8; 62];
    bmp[..2].copy_from_slice(b"BM");
    for (offset, value) in [(2, 62u32), (10, 54), (14, 40), (18, 2), (22, 1)] {
        bmp[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    bmp[26] = 1;
    bmp[28] = 24;
    bmp[54..60].copy_from_slice(&[0, 0, 255, 0, 0, 255]);
    let bitmap = decode(&mut bmp, (1, 8)).unwrap();
    assert_eq!((bitmap.width, bitmap.height), (1, 1));
    assert_eq!(bitmap.pixels, [0, 0, 255, 255]);
    assert_eq!(fit((1200, 600), (320, 600)), (320, 160));
    assert_eq!(fit((600, 1200), (320, 400)), (200, 400));
    assert_eq!(fit((12, 8), (320, 400)), (12, 8));
    assert!(decode(&mut b"not an image".to_owned(), (100, 100)).is_err());
}
