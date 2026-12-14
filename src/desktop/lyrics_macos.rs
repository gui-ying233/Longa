use anyhow::{Context, Result};
use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, rc::Retained,
    sel,
};
use objc2_app_kit::{
    NSAnimatablePropertyContainer, NSAnimationContext, NSAutoresizingMaskOptions, NSBezierPath,
    NSButton, NSColor, NSEvent, NSFont, NSFontWeightSemibold, NSImage, NSLineBreakMode,
    NSTextAlignment, NSTextField, NSView, NSWindow, NSWorkspace,
};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString, ns_string};
use tao::{event_loop::EventLoopWindowTarget, platform::macos::WindowExtMacOS, window::WindowId};

use super::{Frame, builder};
use crate::{DesktopEvent, desktop::Desktop};

pub struct Window {
    caption: Retained<Caption>,
    host: tao::window::Window,
}

struct CaptionControls {
    desktop: Desktop,
    window: WindowId,
    line: Retained<NSTextField>,
    translation: Retained<NSTextField>,
    close: Retained<NSButton>,
}

define_class!(
    #[unsafe(super = NSView)]
    #[thread_kind = MainThreadOnly]
    #[ivars = CaptionControls]
    struct Caption;

    impl Caption {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(layout))]
        fn layout(&self) {
            unsafe { msg_send![super(self), layout] }
            let controls = self.ivars();
            let panel = self.panel_rect();
            let x = panel.origin.x + 42.0;
            let width = (panel.size.width - 84.0).max(0.0);
            let translated = !controls.translation.isHidden();
            let height = if translated { 54.0 } else { 30.0 };
            let top = panel.origin.y + (panel.size.height - height) / 2.0;
            controls.line.setFrame(rect(x, top, width, 30.0));
            controls.translation.setFrame(rect(x, top + 33.0, width, 21.0));
            controls.close.setFrame(rect(panel.origin.x + panel.size.width - 38.0, panel.origin.y + 3.0, 32.0, 30.0));
        }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            let panel = self.panel_rect();
            NSColor::colorWithWhite_alpha(12.0 / 255.0, 0.74).setFill();
            NSBezierPath::fillRect(panel);
            NSColor::colorWithWhite_alpha(235.0 / 255.0, 0.22).setStroke();
            NSBezierPath::strokeRect(rect(
                panel.origin.x + 0.5,
                panel.origin.y + 0.5,
                (panel.size.width - 1.0).max(0.0),
                (panel.size.height - 1.0).max(0.0),
            ));
        }

        #[unsafe(method_id(hitTest:))]
        fn hit_test(&self, point: NSPoint) -> Option<Retained<NSView>> {
            let hit: Option<Retained<NSView>> = unsafe { msg_send![super(self), hitTest: point] };
            hit.map(|hit| {
                let close: &NSView = &self.ivars().close;
                if std::ptr::eq(&*hit, close) {
                    hit
                } else {
                    self.retain().into_super()
                }
            })
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            if let Some(window) = self.window() {
                window.performWindowDragWithEvent(event);
            }
        }

        #[unsafe(method(closeLyrics:))]
        fn close_lyrics(&self, _sender: &NSButton) {
            let controls = self.ivars();
            controls.desktop.post(DesktopEvent::CloseLyrics(controls.window));
        }
    }
);

impl Window {
    pub fn open(target: &EventLoopWindowTarget<DesktopEvent>, desktop: Desktop) -> Result<Self> {
        let mtm = MainThreadMarker::new().context("桌面歌词需要在主线程打开")?;
        let host = builder(target)
            .with_focused(false)
            .with_transparent(true)
            .build(target)
            .context("无法打开桌面歌词窗口")?;
        // Tao owns the AppKit window for as long as the host window is alive.
        let native = unsafe { host.ns_window().cast::<NSWindow>().as_ref() }
            .context("无法取得桌面歌词的 AppKit 窗口")?;
        let content = native.contentView().context("桌面歌词窗口缺少内容视图")?;
        let caption = Caption::new(content.bounds(), desktop, host.id(), mtm)?;
        content.addSubview(&caption);
        native.orderFrontRegardless();
        Ok(Self { caption, host })
    }

    pub fn id(&self) -> WindowId {
        self.host.id()
    }

    pub fn show(&self, frame: &Frame) {
        let controls = self.caption.ivars();
        let line = NSString::from_str(&frame.line);
        if *controls.line.stringValue() != *line {
            controls.line.setStringValue(&line);
            if !NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion() {
                controls.line.setAlphaValue(0.52);
                NSAnimationContext::beginGrouping();
                NSAnimationContext::currentContext().setDuration(0.15);
                controls.line.animator().setAlphaValue(1.0);
                NSAnimationContext::endGrouping();
            } else {
                controls.line.setAlphaValue(1.0);
            }
        }
        let translation = frame.translation.as_deref().filter(|text| !text.is_empty());
        controls.translation.setHidden(translation.is_none());
        controls
            .translation
            .setStringValue(&NSString::from_str(translation.unwrap_or_default()));
        self.caption.setNeedsLayout(true);
    }
}

impl Caption {
    fn new(
        bounds: NSRect,
        desktop: Desktop,
        window: WindowId,
        mtm: MainThreadMarker,
    ) -> Result<Retained<Self>> {
        let line = label(
            ns_string!("暂无歌词"),
            &NSFont::systemFontOfSize_weight(22.0, unsafe { NSFontWeightSemibold }),
            &NSColor::whiteColor(),
            mtm,
        );
        let translation = label(
            ns_string!(""),
            &NSFont::systemFontOfSize(15.0),
            &NSColor::colorWithWhite_alpha(1.0, 0.74),
            mtm,
        );
        translation.setHidden(true);
        let title = ns_string!("关闭桌面歌词");
        let symbol = NSImage::imageWithSystemSymbolName_accessibilityDescription(
            ns_string!("xmark"),
            Some(title),
        )
        .context("无法创建桌面歌词关闭图标")?;
        let close = unsafe { NSButton::buttonWithImage_target_action(&symbol, None, None, mtm) };
        close.setBordered(false);
        close.setContentTintColor(Some(&NSColor::colorWithWhite_alpha(1.0, 0.74)));
        close.setToolTip(Some(title));

        let controls = CaptionControls {
            desktop,
            window,
            line,
            translation,
            close,
        };
        let this = Self::alloc(mtm).set_ivars(controls);
        let view: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: bounds] };
        view.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable,
        );
        view.setWantsLayer(true);
        let controls = view.ivars();
        unsafe {
            controls.close.setTarget(Some(&view));
            controls.close.setAction(Some(sel!(closeLyrics:)));
            view.addSubview(&controls.line);
            view.addSubview(&controls.translation);
            view.addSubview(&controls.close);
        }
        view.setNeedsLayout(true);
        Ok(view)
    }

    fn panel_rect(&self) -> NSRect {
        let bounds = self.bounds().size;
        let width = bounds.width.min(736.0);
        let height = bounds.height.min(72.0);
        rect(
            (bounds.width - width) / 2.0,
            (bounds.height - height) / 2.0,
            width,
            height,
        )
    }
}

fn label(
    value: &NSString,
    font: &NSFont,
    color: &NSColor,
    mtm: MainThreadMarker,
) -> Retained<NSTextField> {
    let text = NSTextField::labelWithString(value, mtm);
    text.setFont(Some(font));
    text.setTextColor(Some(color));
    text.setAlignment(NSTextAlignment::Center);
    if let Some(cell) = text.cell() {
        cell.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        cell.setUsesSingleLineMode(true);
    }
    text
}

fn rect(x: f64, y: f64, width: f64, height: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(width, height))
}
