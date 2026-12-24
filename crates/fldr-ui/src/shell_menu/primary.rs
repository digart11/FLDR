//! One selection, one STA build. Keep the original shell command (including
//! the lazy popup) and send the UI only an ordered list of IDs to promote.
//! Extra handlers own the selection they were queried against. No registry
//! command strings are interpreted and nothing is invoked during discovery.
#![allow(unsafe_code)]

use super::{NativeItemKind, NativeMenuItem};
use std::path::{Path, PathBuf};
use windows::core::{w, GUID, HSTRING, PCWSTR, PWSTR};
use windows::Win32::System::{
    Com::{
        CoCreateInstance, CoTaskMemFree, IDataObject, CLSCTX_INPROC_SERVER, CLSCTX_LOCAL_SERVER,
    },
    SystemServices::SFGAO_FOLDER,
};
use windows::Win32::UI::Shell::{
    AssocQueryStringW, BHID_DataObject, IAssocHandler, IExplorerCommand, IShellItemArray,
    SHAssocEnumHandlers, ASSOCF, ASSOCF_INIT_BYEXENAME, ASSOCF_PER_MACHINE_ONLY, ASSOCF_VERIFY,
    ASSOCSTR_EXECUTABLE, ASSOC_FILTER_RECOMMENDED, ECF_HASSUBCOMMANDS, ECF_ISSEPARATOR,
    ECS_DISABLED, ECS_HIDDEN, SIATTRIBFLAGS_OR,
};

// Classic offsets end below 0x8000. Local UI groups begin at 0x10000.
pub(super) const EXTRA_BASE: u32 = 0x8000;
pub(crate) const MAX_PRIMARY: usize = 3;

#[derive(Clone)]
pub(super) enum ExtraAction {
    Notepad(PathBuf, PathBuf),
    Editor(IAssocHandler, IShellItemArray),
    Explorer(IExplorerCommand, IShellItemArray),
}

impl ExtraAction {
    pub(super) unsafe fn invoke(&self) -> Result<(), String> {
        match self {
            Self::Notepad(exe, file) => std::process::Command::new(exe)
                .arg(file)
                .spawn()
                .map(|_| ())
                .map_err(|e| e.to_string()),
            Self::Editor(handler, selection) => {
                let data: IDataObject = selection
                    .BindToHandler(None, &BHID_DataObject)
                    .map_err(|e| e.to_string())?;
                handler.Invoke(&data).map_err(|e| e.to_string())
            }
            Self::Explorer(command, selection) => {
                if !enabled(command, selection) {
                    return Err("Shell command is no longer available".into());
                }
                command.Invoke(selection, None).map_err(|e| e.to_string())
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Kind {
    Text,
    Image,
    Archive,
    Other,
}

fn file_kind(ext: &str) -> Kind {
    if matches!(
        ext,
        "css"
            | "txt"
            | "ini"
            | "json"
            | "jsonc"
            | "xml"
            | "js"
            | "mjs"
            | "cjs"
            | "log"
            | "cfg"
            | "conf"
            | "config"
            | "md"
            | "toml"
            | "yml"
            | "yaml"
            | "csv"
            | "html"
            | "htm"
            | "rs"
            | "py"
            | "ps1"
            | "bat"
            | "cmd"
            | "sql"
            | "scss"
            | "tsx"
            | "jsx"
            | "c"
            | "ts" | "mts" | "cts" | "cs" | "csproj" | "fs" | "fsx" | "vb"
            | "java" | "kt" | "kts" | "go" | "lua" | "php" | "rb" | "swift"
            | "sh" | "zsh" | "bash" | "psm1" | "psd1" | "pl" | "r" | "dart"
            | "hpp" | "hxx" | "cc" | "cxx" | "vue" | "svelte" | "less" | "sass"
            | "env" | "properties" | "editorconfig" | "gitignore" | "gitattributes"
            | "json5" | "ndjson" | "tsv" | "reg" | "inf" | "sqlproj" | "xaml"
            | "cpp"
            | "h"
    ) {
        Kind::Text
    } else if fldr_model::preview_cache::is_image_ext(ext)
        || matches!(
            ext,
            "heic"
                | "heif"
                | "avif"
                | "psd"
                | "psb"
                | "dng"
                | "raw"
                | "nef"
                | "nrw"
                | "cr2"
                | "cr3"
                | "arw"
                | "raf"
                | "orf"
                | "rw2"
                | "pef"
                | "srw"
                | "jxl"
        )
    {
        Kind::Image
    } else if fldr_core::fs::archive::is_archive_extension(ext)
        || matches!(ext, "gz" | "bz2" | "xz" | "cab" | "zst" | "iso")
    {
        Kind::Archive
    } else {
        Kind::Other
    }
}

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn selection_kind(paths: &[PathBuf]) -> Kind {
    let Some(first) = paths.first() else {
        return Kind::Other;
    };
    let classify = |path: &Path| {
        match path.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_ascii_lowercase().as_str() {
            "dockerfile" | "makefile" | "readme" | "license" | ".env" | ".gitignore"
            | ".gitattributes" | ".editorconfig" | ".npmrc" | ".bashrc" => Kind::Text,
            _ => file_kind(&extension(path)),
        }
    };
    let kind = classify(first);
    if paths
        .iter()
        .skip(1)
        .all(|path| classify(path) == kind)
    {
        kind
    } else {
        Kind::Other
    }
}

// Only actions obtained for this exact selection from a targeted provider
// qualify. Never infer an editor from a translated caption or generic Edit verb.
fn rank(item: &NativeMenuItem, kind: Kind) -> Option<u8> {
    if item.disabled || matches!(item.kind, NativeItemKind::Separator) {
        return None;
    }
    match item.verb.as_deref()? {
        "FLDR.Notepad" if kind == Kind::Text => Some(0),
        "WinRAR" => Some(1),
        "FLDR.Editor" if kind == Kind::Image => Some(2),
        _ => None,
    }
}

fn promote(items: &[NativeMenuItem], kind: Kind) -> Vec<u32> {
    let mut candidates: Vec<_> = items
        .iter()
        .filter_map(|item| rank(item, kind).map(|r| (r, item)))
        .collect();
    candidates.sort_by_key(|(r, _)| *r);
    let mut chosen: Vec<&NativeMenuItem> = Vec::with_capacity(MAX_PRIMARY);
    for (_, item) in candidates {
        if chosen
            .iter()
            .any(|prev| prev.id == item.id || prev.title.eq_ignore_ascii_case(&item.title))
        {
            continue;
        }
        chosen.push(item);
        if chosen.len() == MAX_PRIMARY {
            break;
        }
    }
    chosen.into_iter().map(|item| item.id).collect()
}

unsafe fn executable(flags: ASSOCF, assoc: PCWSTR, op: PCWSTR) -> Option<PathBuf> {
    let mut buf = [0u16; 1024];
    let mut length = buf.len() as u32;
    AssocQueryStringW(
        flags | ASSOCF_VERIFY,
        ASSOCSTR_EXECUTABLE,
        assoc,
        op,
        Some(PWSTR(buf.as_mut_ptr())),
        &mut length,
    )
    .ok()
    .ok()?;
    let end = buf.iter().position(|&v| v == 0)?;
    let path = PathBuf::from(String::from_utf16(&buf[..end]).ok()?);
    path.is_absolute().then_some(path)
}

unsafe fn take_string(value: windows::core::Result<PWSTR>) -> Option<String> {
    let ptr = value.ok()?;
    if ptr.is_null() {
        return None;
    }
    let text = ptr.to_string().ok();
    CoTaskMemFree(Some(ptr.0.cast()));
    text.filter(|s| !s.trim().is_empty())
}

fn add(
    items: &mut Vec<NativeMenuItem>,
    extra: &mut Vec<ExtraAction>,
    action: ExtraAction,
    title: String,
    key: &str,
    kind: NativeItemKind,
) {
    let id = EXTRA_BASE + extra.len() as u32;
    extra.push(action);
    items.push(NativeMenuItem {
        id,
        title,
        verb: Some(key.into()),
        icon: None,
        kind,
        disabled: false,
        is_default: false,
    });
}

fn editor_name(name: &str, kind: Kind) -> bool {
    match kind {
        Kind::Image => matches!(
            name,
            "photoshop.exe"
                | "lightroom.exe"
                | "illustrator.exe"
                | "mspaint.exe"
                | "paintdotnet.exe"
                | "photo.exe"
                | "affinityphoto.exe"
                | "krita.exe"
                | "gimp.exe"
                | "gimp-2.10.exe"
                | "gimp-3.0.exe"
                | "captureone.exe"
        ),
        _ => false,
    }
}

unsafe fn editors(
    path: &Path,
    kind: Kind,
    selection: &IShellItemArray,
    items: &mut Vec<NativeMenuItem>,
    extra: &mut Vec<ExtraAction>,
) {
    if kind == Kind::Text {
        if let Some(exe) = executable(
            ASSOCF_INIT_BYEXENAME | ASSOCF_PER_MACHINE_ONLY,
            w!("notepad.exe"),
            w!("open"),
        ).filter(|p| p.file_name().is_some_and(|s| s.eq_ignore_ascii_case("notepad.exe"))) {
            add(items, extra, ExtraAction::Notepad(exe, path.to_owned()),
                rust_i18n::t!("ctx_edit_in", app = "Notepad").into_owned(),
                "FLDR.Notepad", NativeItemKind::Normal);
        }
        return;
    }
    let ext = HSTRING::from(format!(".{}", extension(path)));
    // Only recommended, known editors for this single type. An executable
    // registered to run a script is never treated as an editor.
    let Ok(handlers) = SHAssocEnumHandlers(&ext, ASSOC_FILTER_RECOMMENDED) else {
        return;
    };
    for _ in 0..12 {
        let mut handler = [None];
        if handlers.Next(&mut handler, None).is_err() {
            break;
        }
        let [Some(handler)] = handler else { break };
        let Some(name) = take_string(handler.GetName()) else {
            continue;
        };
        let exe = Path::new(&name);
        let Some(file) = exe.file_name().and_then(|f| f.to_str()) else {
            continue;
        };
        if !editor_name(&file.to_ascii_lowercase(), kind) {
            continue;
        }
        let Some(label) = take_string(handler.GetUIName()) else {
            continue;
        };
        let lower = label.to_ascii_lowercase();
        if items
            .iter()
            .any(|it| it.title.to_ascii_lowercase().contains(&lower))
        {
            continue;
        }
        let title = rust_i18n::t!("ctx_edit_in", app = label).into_owned();
        add(
            items,
            extra,
            ExtraAction::Editor(handler, selection.clone()),
            title,
            "FLDR.Editor",
            NativeItemKind::Normal,
        );
        break;
    }
}

unsafe fn enabled(cmd: &IExplorerCommand, selection: &IShellItemArray) -> bool {
    cmd.GetState(selection, true)
        .is_ok_and(|state| state & ((ECS_DISABLED.0 | ECS_HIDDEN.0) as u32) == 0)
}

// WinRAR.ShellExtension registers this CLSID for both * and Directory.
// Some installations expose only the Explorer command, absent from HMENU.
// Ask COM for the registered handler. Never load an extension DLL by path.
unsafe fn winrar_command(
    selection: &IShellItemArray,
    items: &mut Vec<NativeMenuItem>,
    extra: &mut Vec<ExtraAction>,
) {
    const WINRAR: GUID = GUID::from_u128(0xb41db860_64e4_11d2_9906_e49fadc173ca);
    let Ok(cmd): windows::core::Result<IExplorerCommand> =
        CoCreateInstance(&WINRAR, None, CLSCTX_INPROC_SERVER | CLSCTX_LOCAL_SERVER)
    else {
        return;
    };
    if !enabled(&cmd, selection) {
        return;
    }
    let Ok(flags) = cmd.GetFlags() else { return };
    let Some(title) = take_string(cmd.GetTitle(selection)) else {
        return;
    };
    let title = title
        .replace("&&", "\0")
        .replace('&', "")
        .replace('\0', "&");
    let title = if title.to_ascii_lowercase().starts_with("winrar") {
        title
    } else {
        format!("WinRAR · {title}")
    };
    let kind = if flags & ECF_HASSUBCOMMANDS.0 as u32 != 0 {
        NativeItemKind::Submenu { children: None }
    } else {
        NativeItemKind::Normal
    };
    add(
        items,
        extra,
        ExtraAction::Explorer(cmd, selection.clone()),
        title,
        "WinRAR",
        kind,
    );
}

pub(super) unsafe fn expand(
    action: &ExtraAction,
    extra: &mut Vec<ExtraAction>,
) -> Vec<NativeMenuItem> {
    let mut items = Vec::new();
    let ExtraAction::Explorer(cmd, selection) = action else {
        return items;
    };
    let Ok(sub) = cmd.EnumSubCommands() else {
        return items;
    };
    for _ in 0..32 {
        let mut child = [None];
        if sub.Next(&mut child, None).is_err() {
            break;
        }
        let [Some(child)] = child else { break };
        let Ok(flags) = child.GetFlags() else {
            continue;
        };
        if flags & ((ECF_ISSEPARATOR.0 | ECF_HASSUBCOMMANDS.0) as u32) != 0
            || !enabled(&child, selection)
        {
            continue;
        }
        let Some(title) = take_string(child.GetTitle(selection)) else {
            continue;
        };
        let title = title
            .replace("&&", "\0")
            .replace('&', "")
            .replace('\0', "&");
        add(
            &mut items,
            extra,
            ExtraAction::Explorer(child, selection.clone()),
            title,
            "WinRAR",
            NativeItemKind::Normal,
        );
    }
    items
}

pub(super) unsafe fn prepare(
    paths: &[PathBuf],
    selection: Option<&IShellItemArray>,
    items: &mut Vec<NativeMenuItem>,
    extra: &mut Vec<ExtraAction>,
) -> Vec<u32> {
    let mut kind = selection_kind(paths);
    if let Some(selection) = selection {
        if matches!(kind, Kind::Text | Kind::Image) {
            if !selection
                .GetAttributes(SIATTRIBFLAGS_OR, SFGAO_FOLDER)
                .is_ok_and(|flags| flags.0 == 0)
            {
                kind = Kind::Other;
            } else if let [path] = paths {
                editors(path, kind, selection, items, extra);
            }
        }
        winrar_command(selection, items, extra);
        // Populate the targeted popup once before publishing. Expanding it
        // must not start a second round of discovery or renumber its children.
        if let Some(root) = items.last_mut().filter(|i| i.verb.as_deref() == Some("WinRAR")
            && matches!(i.kind, NativeItemKind::Submenu { .. })) {
            let action = extra[(root.id - EXTRA_BASE) as usize].clone();
            let children = expand(&action, extra);
            if !children.is_empty() {
                root.kind = NativeItemKind::Submenu { children: Some(children) };
            }
        }
    }
    promote(items, kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: u32, title: &str, verb: &str) -> NativeMenuItem {
        NativeMenuItem {
            id,
            title: title.into(),
            verb: Some(verb.into()),
            disabled: false,
            kind: NativeItemKind::Normal,
            icon: None,
            is_default: false,
        }
    }

    #[test]
    fn classify_the_whole_selection_before_promoting() {
        let kind =
            |names: &[&str]| selection_kind(&names.iter().map(PathBuf::from).collect::<Vec<_>>());
        assert_eq!(
            kind(&[
                "Zażółć.CSS",
                "x.txt",
                "a.INI",
                "y.json",
                "b.XML",
                "x.js",
                "y.LOG", "lib.ts", ".env", "app.cs", "Dockerfile"
            ]),
            Kind::Text
        );
        assert_eq!(
            kind(&["x.dng", "img.CR3", "test.NEF", "y.jpg"]),
            Kind::Image
        );
        assert_eq!(kind(&["x.zip", "y.RAR", "z.7z"]), Kind::Archive);
        for mixed in [
            ["x.ZIP", "x.png"],
            ["x.css", "x.exe"],
            ["x.ini", "New folder"],
        ] {
            assert_eq!(kind(&mixed), Kind::Other);
        }
        assert_eq!(kind(&[]), Kind::Other);
    }

    #[test]
    fn rank_only_enabled_commands_and_keep_native_popup_ids() {
        let mut popup = item(0x20000, "WinRAR", "WinRAR");
        popup.kind = NativeItemKind::Submenu { children: None };
        let mut disabled = item(3, "Not available", "edit");
        disabled.disabled = true;
        let items = [
            item(0, "Properties", "properties"),
            item(1, "Extract all…", "extract"),
            popup,
            item(2, "Browse with ACDSee", "ACDBrowse"),
            item(9, "Browse in Adobe Bridge", "Bridge"),
            disabled,
            item(4, "Edytuj", "EDIT"),
            item(5, "Edytuj", "other"),
            item(6, "7-Zip", "7zip"),
            item(7, "Open with", "openas"),
            item(8, "Delete", "delete"),
        ];
        assert_eq!(promote(&items, Kind::Archive), vec![0x20000]);
        assert_eq!(promote(&items, Kind::Text), vec![0x20000]);
        assert_eq!(promote(&items, Kind::Other), vec![0x20000]);
    }

    #[test]
    fn editor_suggestions_filter_out_script_hosts_and_unrelated_handlers() {
        assert!(!editor_name("code.exe", Kind::Image));
        assert!(editor_name("photoshop.exe", Kind::Image));
        assert!(!editor_name("photoshop.exe", Kind::Text));
        for name in ["cmd.exe", "wscript.exe", "powershell.exe", "code.exe.cmd"] {
            assert!(!editor_name(name, Kind::Text));
        }
        let items = [
            item(1, "Git", "git_shell"),
            item(2, "Editor", "edit"),
            item(3, "Editor 2", "FLDR.Editor"),
            item(4, "Notepad", "FLDR.Notepad"),
        ];
        assert_eq!(promote(&items, Kind::Text), vec![4]);
        assert_eq!(promote(&items, Kind::Image), vec![3]);
        assert!(promote(&items, Kind::Other).is_empty());
    }
}
