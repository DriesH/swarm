mod brand_mark;
mod button;
mod check_row;
mod checkbox;
mod confirm_row;
mod context_menu;
mod dialog;
mod dot_grid;
mod dropdown;
mod file_icon;
mod honeycomb;
mod icon;
mod icon_button;
mod kbd;
mod label;
mod lane_rail;
mod list_row;
mod live_region;
mod menu;
mod output_block;
mod panel;
mod pixel_bee;
mod popover_menu;
mod project_tile;
mod rail_button;
mod resize_handle;
mod scrollbar;
mod segmented_control;
mod status;
mod stepper;
mod switch;
mod system_check_row;
mod tab;
mod tab_bar;
mod tab_strip;
mod tag;
pub(crate) mod text_input;
mod tile_frame;
mod toast;
mod tooltip;
mod tray_chip;
mod tree_row;
mod usage_meter;
mod usage_ring;

pub use brand_mark::*;
pub use button::*;
pub use check_row::*;
pub use checkbox::*;
pub use confirm_row::*;
pub use context_menu::*;
pub use dialog::*;
pub use dot_grid::*;
pub use dropdown::*;
pub use file_icon::*;
pub use honeycomb::*;
pub use icon::*;
pub use icon_button::*;
pub use kbd::*;
pub use label::*;
pub use lane_rail::*;
pub use list_row::*;
pub use live_region::*;
pub use menu::*;
pub use output_block::*;
pub use panel::*;
pub use pixel_bee::*;
pub use popover_menu::*;
pub use project_tile::*;
pub use rail_button::*;
pub use resize_handle::*;
pub use scrollbar::*;
pub use segmented_control::*;
pub use status::*;
pub use stepper::*;
pub use switch::*;
pub use system_check_row::*;
pub use tab::*;
pub use tab_bar::*;
pub use tab_strip::*;
pub use tag::*;
pub use text_input::*;
pub use tile_frame::*;
pub use toast::*;
pub use tooltip::*;
pub use tray_chip::*;
pub use tree_row::*;
pub use usage_meter::*;
pub use usage_ring::*;

use crate::component::ComponentEntry;

/// Every component with a preview, in gallery order. An explicit list keeps
/// the order stable and needs no link-time registration.
pub fn all_components() -> Vec<ComponentEntry> {
    vec![
        ComponentEntry::of::<Icon>(),
        ComponentEntry::of::<Label>(),
        ComponentEntry::of::<Kbd>(),
        ComponentEntry::of::<Button>(),
        ComponentEntry::of::<TextInput>(),
        ComponentEntry::of::<IconButton>(),
        ComponentEntry::of::<RailButton>(),
        ComponentEntry::of::<Switch>(),
        ComponentEntry::of::<Stepper>(),
        ComponentEntry::of::<Checkbox>(),
        ComponentEntry::of::<SegmentedControl>(),
        ComponentEntry::of::<Tab>(),
        ComponentEntry::of::<TabBar>(),
        ComponentEntry::of::<TabStrip>(),
        ComponentEntry::of::<ResizeHandle>(),
        ComponentEntry::of::<Scrollbar>(),
        ComponentEntry::of::<Menu>(),
        ComponentEntry::of::<PopoverMenu>(),
        ComponentEntry::of::<ContextMenu>(),
        ComponentEntry::of::<Dropdown>(),
        ComponentEntry::of::<StatusPill>(),
        ComponentEntry::of::<Tag>(),
        ComponentEntry::of::<CheckRow>(),
        ComponentEntry::of::<SystemCheckRow>(),
        ComponentEntry::of::<OutputBlock>(),
        ComponentEntry::of::<ListRow>(),
        ComponentEntry::of::<LiveRegion>(),
        ComponentEntry::of::<TreeRow>(),
        ComponentEntry::of::<FileIcon>(),
        ComponentEntry::of::<TrayChip>(),
        ComponentEntry::of::<TrayMore>(),
        ComponentEntry::of::<Panel>(),
        ComponentEntry::of::<UsageMeter>(),
        ComponentEntry::of::<UsageDetailMeter>(),
        ComponentEntry::of::<UsageRing>(),
        ComponentEntry::of::<BrandMark>(),
        ComponentEntry::of::<Honeycomb>(),
        ComponentEntry::of::<HoneyFill>(),
        ComponentEntry::of::<PixelBee>(),
        ComponentEntry::of::<DotGrid>(),
        ComponentEntry::of::<LaneRail>(),
        ComponentEntry::of::<ConfirmRow>(),
        ComponentEntry::of::<ProjectTile>(),
        ComponentEntry::of::<TileFrame>(),
        ComponentEntry::of::<Dialog>(),
        ComponentEntry::of::<Toast>(),
        ComponentEntry::of::<Tooltip>(),
    ]
}
