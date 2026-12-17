use anyhow::{Context as _, ensure};
use objc2::runtime::AnyObject;
use objc2_app_kit::{
    NSColor, NSFont, NSFontAttributeName, NSForegroundColorAttributeName, NSGraphicsContext, NSStringDrawing as _,
};
use objc2_application_services::AXUIElement;
use objc2_core_foundation::{CFArray, CFBoolean, CFRetained, CFType, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextGetData, CGColorSpace, CGContext, CGImageAlphaInfo, CGImageByteOrderInfo,
};
use objc2_foundation::{NSDictionary, NSString};

use super::{
    Bounds, Capture, NativeWindow, ax_attribute, ax_bounds, ax_perform, ax_string, confirm_target, is_active,
    limit_activation_wait, list_windows, pointer_element, unique_window,
};
use crate::geometry::{MAX_DIMENSION, Scale};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MenuItem {
    pub(crate) title: String,
    pub(crate) width: u32,
    pub(crate) enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MenuBar {
    pub(crate) window: u32,
    pub(crate) pid: i32,
    pub(crate) title_height: u32,
    pub(crate) zoom: Option<Bounds>,
    pub(crate) items: Vec<MenuItem>,
    pub(crate) selected: Option<(usize, Bounds)>,
}

#[derive(PartialEq)]
pub(crate) struct MenuCommand {
    window: u32,
    item: CFRetained<AXUIElement>,
    title: String,
    bounds: Bounds,
}

impl MenuCommand {
    pub(crate) fn release(self, pressed: Self) -> anyhow::Result<()> {
        ensure!(self == pressed, "menu item changed during click");
        ax_perform(&self.item, "AXPress")
    }
}

fn children(element: &AXUIElement) -> anyhow::Result<Vec<CFRetained<AXUIElement>>> {
    let children = ax_attribute(element, "AXChildren")?
        .downcast::<CFArray>()
        .ok()
        .context("invalid menu children")?;
    // SAFETY: Accessibility attribute arrays contain Core Foundation objects.
    let children = unsafe { CFRetained::cast_unchecked::<CFArray<CFType>>(children) };
    ensure!(children.len() <= 64, "too many menu headings");
    children
        .iter()
        .map(|child| child.downcast::<AXUIElement>().ok().context("invalid menu child"))
        .collect()
}

fn flag(element: &AXUIElement, name: &'static str) -> anyhow::Result<bool> {
    let value = ax_attribute(element, name)?;
    Ok(value
        .downcast_ref::<CFBoolean>()
        .context("invalid menu flag")?
        .as_bool())
}

pub(crate) fn confirm_hover(pid: i32, x: u16, y: u16, hit: &AXUIElement) -> anyhow::Result<()> {
    ensure!(
        *pointer_element(pid, x, y)? == *hit && ax_string(hit, "AXRole").as_deref() == Some("AXMenuItem"),
        "hover target changed"
    );
    Ok(())
}

impl MenuBar {
    fn focused(pid: i32, windows: &[NativeWindow]) -> anyhow::Result<(Self, Vec<CFRetained<AXUIElement>>)> {
        ensure!(is_active(pid), "application is not active");
        // SAFETY: Creating an application element has no preconditions.
        let app = unsafe { AXUIElement::new_application(pid) };
        limit_activation_wait(&app)?;
        let focused = ax_attribute(&app, "AXFocusedWindow")?;
        let focused = focused
            .downcast_ref::<AXUIElement>()
            .context("invalid focused window")?;
        ensure!(
            ax_string(focused, "AXSubrole").as_deref() == Some("AXStandardWindow"),
            "not a document"
        );
        let bounds = ax_bounds(focused)?;
        let index =
            unique_window(windows, pid, bounds, || ax_string(focused, "AXTitle")).context("ambiguous menu owner")?;
        ensure!(!windows[index].is_popup(), "menu owner is a popup");
        let close = ax_attribute(focused, "AXCloseButton")?;
        let close = ax_bounds(close.downcast_ref::<AXUIElement>().context("invalid close button")?)?;
        // The traffic lights are centered vertically in the title bar.
        let height = close
            .y
            .abs_diff(bounds.y)
            .saturating_mul(2)
            .saturating_add(close.height);
        ensure!(
            bounds.contains(close) && (16..=96).contains(&height) && height < bounds.height,
            "no title bar"
        );
        let bar = ax_attribute(&app, "AXMenuBar")?;
        let mut headings = children(bar.downcast_ref::<AXUIElement>().context("invalid menu bar")?)?;
        // The first AXMenuBar child is the Apple menu, regardless of locale.
        // Status items belong to AXExtrasMenuBar, which we never query.
        ensure!(1 < headings.len(), "no application menus");
        headings.remove(0);
        let zoom = ax_attribute(focused, "AXZoomButton")
            .ok()
            .and_then(|button| ax_bounds(button.downcast_ref::<AXUIElement>()?).ok());
        let menu = Self {
            window: windows[index].id,
            pid,
            title_height: height,
            zoom,
            items: Vec::new(),
            selected: None,
        };
        Ok((menu, headings))
    }

    pub(crate) fn read(pid: i32, windows: &[NativeWindow]) -> anyhow::Result<Self> {
        let (mut bar, headings) = Self::focused(pid, windows)?;
        bar.items.reserve(headings.len());
        for (index, heading) in headings.iter().enumerate() {
            let title = ax_string(heading, "AXTitle").context("missing menu title")?;
            ensure!(!title.is_empty() && title.len() <= 512, "unsupported menu title");
            let width = ax_bounds(heading)?.width;
            if flag(heading, "AXSelected")? {
                let menus = children(heading)?;
                bar.selected = Some((index, ax_bounds(menus.first().context("missing dropdown")?)?));
            }
            bar.items.push(MenuItem {
                title,
                width,
                enabled: flag(heading, "AXEnabled")?,
            });
        }
        Ok(bar)
    }

    fn heading(&self, index: usize) -> anyhow::Result<CFRetained<AXUIElement>> {
        let windows = list_windows(&[self.pid])?;
        let (bar, headings) = Self::focused(self.pid, &windows)?;
        ensure!(bar.window == self.window, "menu owner changed");
        let heading = headings.get(index).context("menu removed")?;
        let item = self.items.get(index).context("unknown menu")?;
        ensure!(
            ax_string(heading, "AXTitle").as_ref() == Some(&item.title) && flag(heading, "AXEnabled")?,
            "menu changed or disabled"
        );
        limit_activation_wait(heading)?;
        ensure!(is_active(self.pid), "menu application lost focus");
        Ok(heading.clone())
    }

    pub(crate) fn hover_point(&self, popup: &NativeWindow, (x, y): (u16, u16)) -> Option<(u16, u16)> {
        let Some(zoom) = self.zoom else { return Some((x, y)) };
        if self.selected.is_none()
            || popup.owner != Some(self.window)
            || popup.pid != self.pid
            || !zoom.contains_point(x, y)
        {
            return Some((x, y));
        }
        // AppKit can start window tiling even when a dropdown covers the green button.
        // Hover on the wider side of the button, without changing the menu row.
        let left = popup.bounds.x.max(0);
        let right = popup
            .bounds
            .x
            .saturating_add_unsigned(popup.bounds.width)
            .min(i32::from(u16::MAX));
        let end = zoom.x.saturating_add_unsigned(zoom.width);
        let safe = if zoom.x.saturating_sub(left) < right.saturating_sub(end) {
            end.midpoint(right)
        } else {
            left.midpoint(zoom.x)
        };
        let safe = u16::try_from(safe).ok()?;
        (!zoom.contains_point(safe, y) && popup.bounds.contains_point(safe, y)).then_some((safe, y))
    }

    pub(crate) fn command(&self, popup: &NativeWindow, (x, y): (u16, u16)) -> anyhow::Result<MenuCommand> {
        let (index, root) = self.selected.context("no menu selected")?;
        ensure!(
            popup.pid == self.pid && popup.owner == Some(self.window),
            "menu owner changed"
        );
        let item = confirm_target(popup, x, y, true)?;
        limit_activation_wait(&item)?;
        ensure!(
            ax_string(&item, "AXRole").as_deref() == Some("AXMenuItem") && flag(&item, "AXEnabled")?,
            "not an enabled menu item"
        );
        let bounds = ax_bounds(&item)?;
        ensure!(bounds.contains_point(x, y), "menu item moved");
        let title = ax_string(&item, "AXTitle").context("missing command title")?;
        let heading = self.heading(index)?;
        // AppKit reuses popup windows when switching headings, even while tracking a submenu.
        let mut parent = ax_attribute(&item, "AXParent")?;
        for depth in 0..16 {
            let menu = parent.downcast_ref::<AXUIElement>().context("invalid menu parent")?;
            let rect = ax_bounds(menu)?;
            ensure!(depth != 0 || rect == popup.bounds, "popup moved");
            let owner = ax_attribute(menu, "AXParent")?;
            let owner = owner.downcast_ref::<AXUIElement>().context("invalid menu owner")?;
            if *owner == *heading {
                ensure!(rect == root && flag(&heading, "AXSelected")?, "menu selection changed");
                return Ok(MenuCommand {
                    window: popup.id,
                    item,
                    title,
                    bounds,
                });
            }
            ensure!(
                ax_string(owner, "AXRole").as_deref() == Some("AXMenuItem"),
                "unexpected menu owner"
            );
            parent = ax_attribute(owner, "AXParent")?;
        }
        anyhow::bail!("too many nested menus")
    }

    pub(crate) fn press(&self, index: usize, cancel: bool) -> anyhow::Result<()> {
        let heading = self.heading(index)?;
        if cancel {
            ensure!(flag(&heading, "AXSelected")?, "menu already closed");
            return ax_perform(&heading, "AXCancel");
        }
        ax_perform(&heading, "AXPress")
    }
}

pub(crate) struct Strip {
    pub(crate) menu: MenuBar,
    pub(crate) top: u32,
    pub(crate) height: u32,
    pub(crate) labels: Vec<Bounds>,
    width: u32,
    scale: Scale,
    pixels: Vec<u8>,
}

impl Strip {
    pub(crate) fn matches(&self, menu: &MenuBar, width: u32, scale: Scale) -> bool {
        self.width == width && self.scale == scale && &self.menu == menu
    }

    pub(crate) fn new(menu: &MenuBar, width: u32, scale: Scale) -> Self {
        let top = scale.length(menu.title_height);
        let row = scale.length(24);
        let mut x = 0;
        let mut height = row;
        let mut labels = Vec::new();
        for item in &menu.items {
            let w = scale.length(item.width.max(24)).min(width);
            if width - x < w {
                height += row;
                x = 0;
            }
            labels.push(Bounds {
                x: i32::try_from(x).expect("bounded window width"),
                y: i32::try_from(top + height - row).expect("bounded menu rows"),
                width: w,
                height: row,
            });
            x += w;
        }
        Self {
            menu: menu.clone(),
            top,
            height,
            labels,
            width,
            scale,
            pixels: Vec::new(),
        }
    }

    pub(crate) fn compose(&mut self, frame: &mut Capture, displayed_height: u32) -> anyhow::Result<()> {
        ensure!(
            frame.width == self.width && self.top + self.height <= displayed_height,
            "window changed before menu composition"
        );
        if self.pixels.is_empty() {
            self.pixels = self.render()?;
        }
        let start = usize::try_from(self.top * self.width * 4)?;
        let len = frame.bgra.len();
        // A deferred frame already contains the strip, whereas a new stream sample has only native pixels.
        if frame.height != displayed_height {
            ensure!(
                frame.height + self.height == displayed_height,
                "unexpected menu capture height"
            );
            frame.bgra.reserve_exact(self.pixels.len());
            frame.bgra.resize(len + self.pixels.len(), 0);
            frame.bgra.copy_within(start..len, start + self.pixels.len());
            frame.height += self.height;
        }
        frame.bgra[start..start + self.pixels.len()].copy_from_slice(&self.pixels);
        Ok(())
    }

    fn render(&self) -> anyhow::Result<Vec<u8>> {
        ensure!(
            self.width <= u32::from(MAX_DIMENSION) && self.height <= u32::from(MAX_DIMENSION),
            "oversized menu"
        );
        let width = usize::try_from(self.width)?;
        let height = usize::try_from(self.height)?;
        let space = CGColorSpace::new_device_rgb().context("missing RGB color space")?;
        // SAFETY: CoreGraphics owns the allocation for this bounded, packed BGRA bitmap.
        let context = unsafe {
            CGBitmapContextCreate(
                core::ptr::null_mut(),
                width,
                height,
                8,
                width * 4,
                Some(&space),
                CGImageByteOrderInfo::Order32Little.0 | CGImageAlphaInfo::PremultipliedFirst.0,
            )
        }
        .context("cannot allocate menu bitmap")?;
        let graphics = NSGraphicsContext::graphicsContextWithCGContext_flipped(&context, false);
        NSGraphicsContext::saveGraphicsState_class();
        NSGraphicsContext::setCurrentContext(Some(&graphics));
        NSColor::windowBackgroundColor().setFill();
        CGContext::fill_rect(
            Some(&context),
            CGRect::new(
                CGPoint::ZERO,
                CGSize::new(f64::from(self.width), f64::from(self.height)),
            ),
        );
        let font_size = 13.0 * f64::from(self.scale.percent()) / 100.0;
        for (i, (item, label)) in self.menu.items.iter().zip(&self.labels).enumerate() {
            let selected = self.menu.selected.is_some_and(|(index, _)| index == i);
            let color = if selected {
                NSColor::selectedMenuItemTextColor()
            } else if item.enabled {
                NSColor::labelColor()
            } else {
                NSColor::disabledControlTextColor()
            };
            let font = if i == 0 {
                NSFont::boldSystemFontOfSize(font_size)
            } else {
                NSFont::systemFontOfSize(font_size)
            };
            // SAFETY: These immutable AppKit keys take an NSFont and NSColor respectively.
            let keys = unsafe { [NSFontAttributeName, NSForegroundColorAttributeName] };
            let attrs = NSDictionary::<NSString, AnyObject>::from_slices(&keys, &[&font, &color]);
            let title = NSString::from_str(&item.title);
            let size = CGSize::new(f64::from(label.width), f64::from(label.height));
            let origin = CGPoint::new(
                f64::from(label.x),
                f64::from(self.height + self.top) - f64::from(label.y) - size.height,
            );
            let rect = CGRect::new(origin, size);
            CGContext::save_g_state(Some(&context));
            CGContext::clip_to_rect(Some(&context), rect);
            if selected {
                NSColor::selectedContentBackgroundColor().setFill();
                CGContext::fill_rect(Some(&context), rect);
            }
            // SAFETY: The attributes use the documented key and value types for NSStringDrawing.
            let text = unsafe { title.sizeWithAttributes(Some(&attrs)) };
            let point = CGPoint::new(
                origin.x + ((size.width - text.width) / 2.0).max(0.0),
                origin.y + (size.height - text.height) / 2.0,
            );
            // SAFETY: Draw with the same validated font and color in the current bitmap context.
            unsafe { title.drawAtPoint_withAttributes(point, Some(&attrs)) };
            CGContext::restore_g_state(Some(&context));
        }
        NSColor::separatorColor().setFill();
        CGContext::fill_rect(
            Some(&context),
            CGRect::new(CGPoint::ZERO, CGSize::new(f64::from(self.width), 1.0)),
        );
        NSGraphicsContext::restoreGraphicsState_class();
        let data = CGBitmapContextGetData(Some(&context));
        ensure!(!data.is_null(), "missing menu bitmap");
        // SAFETY: The context owns height rows of width * 4 bytes until after the copy.
        Ok(unsafe { core::slice::from_raw_parts(data.cast::<u8>(), width * height * 4) }.to_vec())
    }
}
