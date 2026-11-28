use super::{CommanderWindow, Editor, UiSignal, image};
use crate::{
    preview::Preview,
    viewer::{RasterImage, SVG_RASTER_LIMIT, SvgImage},
};
use slint::ComponentHandle;
use std::sync::{Arc, mpsc};

pub(super) struct Request<'a> {
    source: &'a Arc<SvgImage>,
    initial_edge: u32,
    target_edge: u32,
}

impl<'a> Request<'a> {
    fn new(source: &'a Arc<SvgImage>, initial: &RasterImage, logical_edge: f32, dpi: f32) -> Self {
        let physical_edge = (logical_edge * dpi)
            .round()
            .clamp(0.0, SVG_RASTER_LIMIT as f32);
        Self {
            source,
            initial_edge: initial.size[0].max(initial.size[1]) as u32,
            target_edge: physical_edge as u32,
        }
    }

    pub(super) fn viewer(editor: Option<&'a Editor>, ui: &CommanderWindow) -> Option<Self> {
        let editor = editor?;
        let svg = editor.svg.as_ref().filter(|svg| !svg.show_xml)?;
        Some(Self::new(
            &svg.image,
            editor.image.as_ref()?,
            ui.get_viewer_picture_edge(),
            ui.window().scale_factor(),
        ))
    }

    pub(super) fn preview(preview: &'a Preview, ui: &CommanderWindow) -> Option<Self> {
        let source = preview.svg.as_ref().filter(|_| !preview.svg_xml)?;
        let [width, height] = source.size();
        let [available_width, available_height] = [
            ui.get_preview_picture_width(),
            ui.get_preview_picture_height(),
        ];
        let scale = (available_width / width).min(available_height / height);
        Some(Self::new(
            source,
            preview.image.as_ref()?,
            width.max(height) * scale,
            ui.window().scale_factor(),
        ))
    }
}

/// Keep the last bitmap on screen while rendering a new size off the UI thread.
#[derive(Default)]
pub(super) struct Cache {
    source: Option<Arc<SvgImage>>,
    attempted_edge: u32,
    pending: Option<mpsc::Receiver<Result<RasterImage, String>>>,
}

impl Cache {
    fn matches(&self, request: &Request<'_>) -> bool {
        self.source
            .as_ref()
            .is_some_and(|source| Arc::ptr_eq(source, request.source))
    }

    pub(super) fn needs_render(&self, request: Option<Request<'_>>) -> bool {
        request.is_some_and(|request| {
            request.target_edge != 0
                && (!self.matches(&request)
                    || (self.pending.is_none() && self.attempted_edge != request.target_edge))
        })
    }

    pub(super) fn update(
        &mut self,
        request: Option<Request<'_>>,
        ctx: &UiSignal,
    ) -> Option<slint::Image> {
        let Some(request) = request else {
            *self = Self::default();
            return None;
        };
        if !self.matches(&request) {
            *self = Self {
                source: Some(request.source.clone()),
                attempted_edge: request.initial_edge,
                pending: None,
            };
        }
        let result = crate::background::poll(&mut self.pending);
        let edge = request.target_edge;
        if edge == self.attempted_edge || edge == 0 {
            return result.and_then(Result::ok).as_ref().map(image);
        }
        if self.pending.is_none() {
            // Changes made during a render coalesce into the latest requested size.
            let (send, receive) = mpsc::channel();
            self.pending = Some(receive);
            self.attempted_edge = edge;
            let svg = request.source.clone();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let _ = send.send(svg.render(edge as f32).map_err(|error| error.to_string()));
                ctx.request_repaint();
            });
        }
        None
    }
}
