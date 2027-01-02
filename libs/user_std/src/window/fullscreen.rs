use super::Window;
use super::surface::Direct;
use crate::Error;
use crate::graphics::{ImageDesc, Images, Presentation};
use crate::ipc::words;
use crate::object::Endpoint;
use crate::service::{Result, SHUTDOWN};
use user_api::Handle;
use user_api::memory::View;
use user_api::message::{Grant, Message};
use user_api::user_types::object::QueueOwner;
use windward_protocol::window::Event;
use windward_protocol::window::WindowRequest;
use windward_protocol::{display, session, surface};

pub(super) struct Fullscreen {
    output: Option<u64>,
    display: u64,
    pub token: [u8; 16],
    pub presentation: Option<Handle>,
    pub visible: bool,
    raw: Option<(View, ImageDesc)>,
    raw_ready: bool,
}

impl Window {
    pub unsafe fn request_raw_fullscreen(&mut self, required: bool) -> Result<()> {
        if self.desc.buffers != 1 || self.stream_queue.is_some() || self.direct.is_some() {
            return Err(Error::InvalidArgument.into());
        }
        self.request(WindowRequest::Fullscreen)?;
        self.raw_request = if required { 2 } else { 1 };
        Ok(())
    }

    pub unsafe fn raw_framebuffer(&self) -> Option<(*mut u8, ImageDesc)> {
        let direct = self.direct.as_ref().filter(|f| f.raw_ready)?;
        let (view, image) = direct.raw.as_ref()?;
        Some((view.as_ptr(), *image))
    }

    pub fn raw_frame_ready(&mut self) -> Result<()> {
        let direct = self
            .direct
            .as_mut()
            .filter(|f| f.raw_ready)
            .ok_or(Error::SessionUnavailable)?;
        if !direct.visible {
            let endpoint = direct
                .presentation
                .as_ref()
                .ok_or(Error::SessionUnavailable)?;
            Message::new(display::FIRST_PRESENT, &direct.token, &[])?.send(endpoint)?;
            direct.visible = true;
        }
        Ok(())
    }

    pub(super) fn presentation(
        &mut self,
        sender: u64,
        kind: u32,
        data: &[u8],
        adapter: Option<Handle>,
        section: Option<Handle>,
    ) -> Result<Option<Event>> {
        if sender == self.session_pid && kind == SHUTDOWN {
            return Ok(Some(Event::CloseRequested));
        }
        if sender == self.session_pid && kind == session::REGISTER {
            if words(data) != Some([self.id]) {
                return Ok(Some(Event::SurfaceFailed));
            }
            if self.direct.is_some() {
                return Ok(None);
            }
            Message::new(surface::DIRECT, &self.id.to_le_bytes(), &[])?.send(&self.manager)?;
            self.direct = Some(Fullscreen {
                output: None,
                display: 0,
                token: [0; 16],
                presentation: None,
                visible: false,
                raw: None,
                raw_ready: false,
            });
            return Ok(None);
        }
        let Some(f) = self.direct.as_mut() else {
            return Ok(None);
        };
        if sender == self.pid && kind == surface::DIRECT {
            let [id, output, version] = words(data).ok_or(Error::InvalidData)?;
            if id != self.id || version != surface::VERSION {
                self.direct = None;
                self.buffers.direct = None;
                self.raw_request = 0;
                return Ok(Some(Event::FullscreenEnded));
            }
            f.output = Some(output);
            return Ok(None);
        }
        if sender == self.session_pid && kind == session::ACTIVATE {
            let [id, epoch, pid, window] = words(data).ok_or(Error::InvalidData)?;
            if f.output != Some(id) || window != self.id || epoch == 0 || f.presentation.is_some() {
                return Ok(None);
            }
            let presentation = Endpoint::DisplayPresentation.open(0)?;
            if presentation.query::<QueueOwner>()?.pid != pid || pid == 0 {
                return Err(Error::SessionAccessDenied.into());
            }
            f.display = pid;
            f.token
                .copy_from_slice([id, epoch].map(u64::to_le_bytes).as_flattened());
            let mut data = f.token.to_vec();
            data.extend_from_slice(&self.desc.encode().to_le_bytes());
            data.push(self.raw_request);
            Message::new(
                display::CONNECT,
                &data,
                &[Grant::queue(self.queue.handle())],
            )?
            .send(&presentation)?;
            f.presentation = Some(presentation);
            return Ok(None);
        }
        if sender != f.display || f.display == 0 {
            return Ok(None);
        }
        let Some(body) = data.strip_prefix(&f.token) else {
            return Ok(None);
        };
        let presentation = f.presentation.as_ref().ok_or(Error::InvalidData)?;
        match kind {
            display::RAW_OFFER if self.raw_request != 0 && f.raw.is_none() => {
                let image = ImageDesc::from_le_bytes(body.try_into()?);
                if !image.valid() {
                    return Err(Error::InvalidData.into());
                }
                let view = View::reserve(image.size as usize)?;
                Message::new(display::RAW_VIEW, &f.token, &[Grant::view(view.handle())])?
                    .send(presentation)?;
                f.raw = Some((view, image));
            }
            display::RAW_READY if f.raw.is_some() && body.is_empty() => {
                f.raw_ready = true;
                self.raw_request = 0;
                return Ok(Some(Event::FullscreenReady));
            }
            display::RAW_UNAVAILABLE if body.is_empty() => {
                self.direct = None;
                self.raw_request = 0;
                return Ok(Some(Event::SurfaceFailed));
            }
            display::STREAM if self.buffers.direct.is_none() && f.raw.is_none() => {
                self.raw_request = 0;
                let (images, refresh) = Images::receive(body, section.ok_or(Error::InvalidData)?)?;
                let epoch = u64::from_le_bytes(f.token[8..].try_into()?);
                let stream = Presentation::new(adapter.ok_or(Error::InvalidData)?, epoch)?;
                let mode = images.image;
                let mut layout = surface::Layout::new(mode.width, mode.height, self.desc)
                    .ok_or(Error::InvalidData)?;
                layout.pitch = mode.pitch as usize;
                layout.bytes = mode.size as usize;
                self.buffers.direct = Some(Direct {
                    images,
                    stream,
                    first: true,
                    layout,
                    refresh,
                });
                self.buffers.dirty = Some(layout.extent);
                return Ok(Some(Event::FullscreenReady));
            }
            display::STOP | display::LOST if body.is_empty() => {
                self.buffers.direct = None;
                self.raw_request = 0;
                if kind == display::STOP {
                    let _ = Message::new(display::STOPPED, &f.token, &[])?.send(presentation);
                }
                self.direct = None;
                return Ok(Some(Event::FullscreenEnded));
            }
            _ => {}
        }
        Ok(None)
    }
}
