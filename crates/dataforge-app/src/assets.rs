//! Icons for the app: the component library's default bundle plus the extra
//! Lucide icons Dataforge draws. Embedding only what is used keeps the binary
//! small; add an icon to the list below before using it.

use std::borrow::Cow;

use gpui_kit::{AssetSource, Result, SharedString};

gpui_kit::assets::icon_assets!(
    ExtraIcons,
    [
        Server,
        Database,
        Table,
        Key,
        FileCode,
        Folder,
        FolderOpen,
        Plus,
        PanelLeft,
        PanelRight,
        Layers,
        Eye,
        CircleAlert,
        ListEnd,
        Clock,
        SquarePen,
        ChevronFirst,
        ChevronLast,
        Funnel,
        Columns3,
        ListTree,
        Lock,
        Info,
        Download
    ]
);

pub struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        match ExtraIcons.load(path)? {
            Some(bytes) => Ok(Some(bytes)),
            None => gpui_kit::assets::Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut names = ExtraIcons.list(path)?;
        names.extend(gpui_kit::assets::Assets.list(path)?);
        names.sort();
        names.dedup();
        Ok(names)
    }
}
