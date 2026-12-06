use std::{
    fs::{File, OpenOptions},
    io,
    mem::{self, MaybeUninit},
    os::fd::AsRawFd,
    ptr::{self, NonNull},
};

use fluxemu_graphics::{
    rgb565::Rgb565Order,
    texture::{RefMutTexture, RefTexture},
};
use nalgebra::Vector2;
use palette::cast::Packed;
use thiserror::Error;

use crate::sys;

// FIXME: Many of the stuff we are pulling from sys::* should probably be in libc::*

const DEVICE_PATH: &str = "/dev/fb0";
const MAP_FAILED: usize = usize::MAX;

pub type Pixel = Packed<Rgb565Order, u16>;

#[derive(Debug, Error)]
pub enum FramebufferError {
    #[error("Could not access framebuffer device: {0}")]
    Device(#[from] io::Error),
    #[error("Unsupported framebuffer pixel format {0}")]
    UnsupportedFormat(u8),
    #[error("Unsupported framebuffer stride of {0} bytes")]
    UnsupportedStride(u16),
    #[error(
        "Invalid framebuffer geometry ({width}x{height}, stride {stride} pixels, buffer {fblen} \
         bytes)"
    )]
    InvalidGeometry {
        width: usize,
        height: usize,
        stride: usize,
        fblen: usize,
    },
    #[error("Framebuffer mapping is not aligned for pixel access")]
    UnalignedMapping,
}

pub struct Framebuffer {
    // Aligned mmap backing `plane_info.fblen` bytes, spanning `page_count * page_length` pixels
    mapping: NonNull<[Pixel]>,
    dimensions: Vector2<usize>,
    stride: usize,
    page_length: usize,
    page_count: usize,
    back_page: usize,
    file: File,
    area: sys::fb_area_s,
    plane_info: sys::fb_planeinfo_s,
}

impl Framebuffer {
    pub fn open() -> Result<Self, FramebufferError> {
        let mut options = OpenOptions::new();
        options.read(true).write(true);

        let file = match options.open(DEVICE_PATH) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                register_device()?;
                options.open(DEVICE_PATH)?
            }
            Err(error) => return Err(error.into()),
        };

        let video_info: sys::fb_videoinfo_s = query(&file, sys::FBIOGET_VIDEOINFO)?;
        let plane_info: sys::fb_planeinfo_s = query(&file, sys::FBIOGET_PLANEINFO)?;

        // FIXME: We only support RGB565 for now
        if u32::from(video_info.fmt) != sys::FB_FMT_RGB16_565 {
            return Err(FramebufferError::UnsupportedFormat(video_info.fmt));
        }

        if !usize::from(plane_info.stride).is_multiple_of(size_of::<Pixel>()) {
            return Err(FramebufferError::UnsupportedStride(plane_info.stride));
        }

        let dimensions = Vector2::new(video_info.xres as usize, video_info.yres as usize);
        let stride = usize::from(plane_info.stride) / size_of::<Pixel>();

        if dimensions.min() == 0 || stride < dimensions.x {
            return Err(FramebufferError::InvalidGeometry {
                width: dimensions.x,
                height: dimensions.y,
                stride,
                fblen: plane_info.fblen,
            });
        }

        let Some(page_length) = stride.checked_mul(dimensions.y) else {
            return Err(FramebufferError::InvalidGeometry {
                width: dimensions.x,
                height: dimensions.y,
                stride,
                fblen: plane_info.fblen,
            });
        };

        let Some(page_bytes) = page_length.checked_mul(size_of::<Pixel>()) else {
            return Err(FramebufferError::InvalidGeometry {
                width: dimensions.x,
                height: dimensions.y,
                stride,
                fblen: plane_info.fblen,
            });
        };

        let page_count =
            (plane_info.yres_virtual as usize / dimensions.y).min(plane_info.fblen / page_bytes);

        if page_count == 0 {
            return Err(FramebufferError::InvalidGeometry {
                width: dimensions.x,
                height: dimensions.y,
                stride,
                fblen: plane_info.fblen,
            });
        }

        // FIXME: Replace the memory mapping code with `memmap2` when it is possible to compile it for NuttX
        let mapping = unsafe {
            libc::mmap(
                ptr::null_mut(),
                plane_info.fblen,
                (sys::PROT_READ | sys::PROT_WRITE) as i32,
                sys::MAP_SHARED as i32,
                file.as_raw_fd(),
                0,
            )
        };

        if mapping.addr() == MAP_FAILED {
            return Err(io::Error::last_os_error().into());
        }

        let Some(mapping) = NonNull::new(mapping.cast::<Pixel>()) else {
            // SAFETY: mapping was returned by `mmap` with length `plane_info.fblen`
            unsafe { libc::munmap(mapping, plane_info.fblen) };
            return Err(FramebufferError::UnalignedMapping);
        };

        if !mapping.as_ptr().is_aligned() {
            // SAFETY: mapping was returned by `mmap` with length `plane_info.fblen`
            unsafe { libc::munmap(mapping.as_ptr().cast(), plane_info.fblen) };
            return Err(FramebufferError::UnalignedMapping);
        }

        Ok(Self {
            mapping: NonNull::slice_from_raw_parts(mapping, page_count * page_length),
            dimensions,
            stride,
            page_length,
            page_count,
            back_page: page_count - 1,
            file,
            area: sys::fb_area_s {
                x: 0,
                y: 0,
                w: video_info.xres,
                h: video_info.yres,
            },
            plane_info,
        })
    }

    pub fn back_page(&mut self) -> RefMutTexture<'_, Pixel> {
        let start = self.back_page * self.page_length;
        // SAFETY: `self.mapping` is valid for the lifetime of `self` and uniquely borrowed via `&mut self`
        let page = &mut unsafe { self.mapping.as_mut() }[start..start + self.page_length];

        RefMutTexture::from_storage(self.stride, self.dimensions.y, page)
            .view_owned(..self.dimensions.x, ..)
    }

    pub fn front_page(&self) -> RefTexture<'_, Pixel> {
        let front_index = (self.back_page + self.page_count - 1) % self.page_count;
        let start = front_index * self.page_length;
        // SAFETY: `self.mapping` is valid for the lifetime of `self`
        let page = &unsafe { self.mapping.as_ref() }[start..start + self.page_length];

        RefTexture::from_storage(self.stride, self.dimensions.y, page)
            .view_owned(..self.dimensions.x, ..)
    }

    pub fn wait_for_back_page(&self) -> Result<(), io::Error> {
        if self.page_count == 1 {
            return Ok(());
        }

        let mut poll_descriptor: sys::pollfd = unsafe { mem::zeroed() };
        poll_descriptor.fd = self.file.as_raw_fd();
        poll_descriptor.events = libc::POLLOUT as _;

        loop {
            if unsafe { sys::poll(&raw mut poll_descriptor, 1, -1) } >= 0 {
                return Ok(());
            }

            let error = io::Error::last_os_error();

            if error.raw_os_error() != Some(libc::EINTR) {
                return Err(error);
            }
        }
    }

    pub fn present(&mut self) -> Result<(), io::Error> {
        if self.page_count == 1 {
            return self.update();
        }

        self.plane_info.yoffset = self.back_page as u32 * u32::from(self.area.h);

        let result = unsafe {
            libc::ioctl(
                self.file.as_raw_fd(),
                sys::FBIOPAN_DISPLAY as i32,
                &raw const self.plane_info,
            )
        };

        if result < 0 {
            return Err(io::Error::last_os_error());
        }

        self.back_page = (self.back_page + 1) % self.page_count;

        Ok(())
    }

    fn update(&self) -> Result<(), io::Error> {
        let result = unsafe {
            libc::ioctl(
                self.file.as_raw_fd(),
                sys::FBIO_UPDATE as i32,
                &raw const self.area,
            )
        };

        if result < 0 {
            let error = io::Error::last_os_error();

            if error.raw_os_error() != Some(libc::ENOTTY) {
                return Err(error);
            }
        }

        Ok(())
    }
}

impl Drop for Framebuffer {
    fn drop(&mut self) {
        // SAFETY: `mapping` was returned by `mmap` with length `self.plane_info.fblen` and is unmapped once here
        unsafe { libc::munmap(self.mapping.cast().as_ptr(), self.plane_info.fblen) };
    }
}

#[cfg(not(video_fb))]
fn register_device() -> Result<(), io::Error> {
    Err(io::Error::from_raw_os_error(libc::ENODEV))
}

#[cfg(video_fb)]
fn register_device() -> Result<(), io::Error> {
    const DISPLAY: i32 = 0;
    const PLANE: i32 = 0;

    let result = unsafe { sys::up_fbinitialize(DISPLAY) };
    if result < 0 {
        return Err(io::Error::from_raw_os_error(-result));
    }

    let vtable = unsafe { sys::up_fbgetvplane(DISPLAY, PLANE) };
    if vtable.is_null() {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }

    let result = unsafe { sys::fb_register_device(DISPLAY, PLANE, vtable) };
    if result < 0 {
        return Err(io::Error::from_raw_os_error(-result));
    }

    Ok(())
}

fn query<T>(file: &File, request: u32) -> Result<T, io::Error> {
    let mut value = MaybeUninit::<T>::zeroed();

    let result = unsafe { libc::ioctl(file.as_raw_fd(), request as i32, value.as_mut_ptr()) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(unsafe { value.assume_init() })
}
