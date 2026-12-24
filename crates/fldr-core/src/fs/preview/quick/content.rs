//! Bounded adapters for the existing read-only preview providers.
use super::{raster, Picture, Version, MAX_EDGE, MIB};
use crate::fs::preview::{self, syntax};
use fldr_model::preview_cache::{self, PreviewResult};
use std::{io::Read, path::Path};

pub enum Reading {
    Plain(String),
    Code(String),
    Markdown(String),
}

#[derive(Default)]
pub struct Content {
    pub picture: Option<Picture>,
    pub animation: Option<Vec<u8>>,
    pub reading: Option<Reading>,
    pub details: Vec<String>,
    pub pages: u32,
    pub audio: bool,
    pub photo: bool,
}

fn prefix(path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    std::fs::File::open(path).and_then(|file| file.take(limit).read_to_end(&mut bytes))
        .map_err(|e| e.to_string())?;
    Ok(bytes)
}

fn read_text(v: &Version, ext: &str, out: &mut Content) -> Result<(), String> {
    const CAP: u64 = 128 * 1024;
    let bytes = prefix(&v.path, CAP)?;
    let clipped = v.bytes > CAP;
    let (mut source, encoding) = if bytes.starts_with(&[255,254]) || bytes.starts_with(&[254,255]) {
        let little = bytes[0] == 255;
        let units: Vec<_> = bytes[2..].chunks_exact(2).map(|b| if little {
            u16::from_le_bytes([b[0],b[1]]) } else { u16::from_be_bytes([b[0],b[1]]) }).collect();
        (String::from_utf16_lossy(&units), if little {"UTF-16 LE"} else {"UTF-16 BE"})
    } else {
        let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
        if bytes.contains(&0) { return Ok(()); }
        let s = match std::str::from_utf8(bytes) {
            Ok(s) => s,
            Err(e) if clipped && e.error_len().is_none() => std::str::from_utf8(&bytes[..e.valid_up_to()]).unwrap_or(""),
            Err(_) => return Ok(()),
        };
        (s.to_owned(), "UTF-8")
    };
    let count = source.lines().count();
    let lang = syntax::detect_lang(ext);
    let markdown = preview::markdown::is_markdown_ext(ext);
    let label = if markdown {"Markdown".to_owned()} else {format!("{lang:?}")};
    out.details.push(format!("{label} · {encoding}"));
    if !clipped { out.details.push(format!("{count} lines")); }
    if clipped || count > 2000 { out.details.push("Partial preview".into()); }
    if count > 2000 {
        if let Some((end, _)) = source.match_indices('\n').nth(1999) {
            source.truncate(end + 1);
        }
    }
    out.reading = Some(if markdown {
        // A preview must not fetch linked images or open sibling resources.
        // Neutralize Markdown images and raw HTML before handing text to GPUI.
        Reading::Markdown(source.replace("![", "\\![").replace('<', "&lt;"))
    } else if matches!(lang, syntax::LangKind::Plain) || source.lines().any(|s|s.len()>8192) {
        Reading::Plain(source)
    } else {
        // Keep the source intact. Reassembling lexer spans changes line
        // endings and used to add a newline to the clipboard at EOF.
        Reading::Code(source)
    });
    Ok(())
}

fn office(v: &Version, ext: &str, out: &mut Content) -> Result<(),String> {
    if !matches!(ext,"csv"|"tsv") && v.bytes > 32*MIB {return Err("Document exceeds preview limit".into());}
    if matches!(ext,"docx"|"xlsx"|"ods"|"pptx") {
        let file=std::fs::File::open(&v.path).map_err(|e|e.to_string())?;
        let mut zip=zip::ZipArchive::new(file).map_err(|e|e.to_string())?;
        if zip.len()>4096 {return Err("Too many document parts".into());}
        let mut bytes=0u64;
        for i in 0..zip.len(){
            bytes=bytes.saturating_add(zip.by_index_raw(i).map_err(|e|e.to_string())?.size());
            if bytes>48*MIB {return Err("Expanded document exceeds preview limit".into());}
        }
    }
    if ext == "docx" {
        let (source, partial) = preview::document::quick_document(&v.path)
            .map_err(|error| format!("DOCX: {error}"))?;
        if partial { out.details.push("Partial preview".into()); }
        out.reading = Some(Reading::Markdown(source));
        return Ok(());
    }
    let (lines,partial) = match crate::ext::runner::native_document_preview(&v.path) {
        PreviewResult::Table{headers,rows,truncated} => {
            let mut lines=vec![headers.join("    ")];
            lines.extend(rows.iter().take(300).map(|r|r.join("    ")));
            (lines,truncated || rows.len()>300)
        }
        PreviewResult::Document{blocks,truncated,..} => (blocks,truncated),
        PreviewResult::Presentation{slides,truncated} => (slides.into_iter().map(|s|format!("{}\n{}",s.title,s.body.join("\n"))).collect(),truncated),
        PreviewResult::Error(e)=>return Err(e),
        _=>return Ok(()),
    };
    let mut source=String::new();
    for line in lines {
        if source.len()>=128*1024 {break}
        source.extend(line.chars().take(8192));
        source.push('\n');
    }
    if partial || source.len()>=128*1024 {out.details.push("Partial preview".into());}
    out.reading=Some(Reading::Plain(source));
    Ok(())
}

fn embedded(data:&[u8])->Option<&[u8]> {
    // One bounded pass, including nested EXIF thumbnails.
    let mut start=None;
    let mut nested = 0usize;
    let mut best=&data[..0];
    for (i,pair) in data.windows(2).enumerate() {
        if pair == [255,216] && data.get(i+2) == Some(&255) {
            if start.is_none() { start = Some(i); } else { nested += 1; }
        }
        if pair == [255,217] {
            if nested != 0 {
                nested -= 1;
                continue;
            }
            if let Some(s) = start.take() {
                if i + 2 - s > best.len() { best = &data[s..i+2]; }
            }
        }
    }
    (best.len()>=1024).then_some(best)
}

pub fn load(v:&Version, edge:u32, page:u32, cancelled:impl Fn()->bool)->Result<Content,String>{
    load_progressive(v, edge, page, cancelled, None, |_| {})
}

// The initial frame is ephemeral. Only the primary render may enter the viewer cache.
pub fn load_progressive(v:&Version, edge:u32, page:u32, cancelled:impl Fn()->bool,
    control:Option<&preview::heif::DecodeControl>, preview:impl FnOnce(Picture))->Result<Content,String>{
    let mut out=Content::default();
    if !v.file || cancelled(){return Err("Item unavailable".into());}
    let path=&v.path;
    let ext=path.extension().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
    let ext=ext.as_str();
    let heif = preview::heif::supported(path);
    let edge=edge.clamp(1,if heif { 16384 } else { MAX_EDGE });
    let raw=matches!(ext,"cr2"|"cr3"|"nef"|"nrw"|"arw"|"dng"|"raf"|"orf"|"rw2"|"pef"|"srw"|"rwl"|"3fr");
    if ext == "apng" || preview_cache::is_image_ext(ext){
        out.photo=true;
        out.picture=super::decode_with_animation(v,edge,&cancelled,&mut out.animation)?;
    } else if ext=="pdf" {
        #[cfg(windows)] {
            let p=fldr_win_space::pdf::render_page_png(path,page,edge)?;
            out.pages=p.count;
            out.details.push(format!("Page {} / {} · {:.0} × {:.0} pt",page+1,p.count,p.points.0,p.points.1));
            out.picture=raster(&p.png,edge,&cancelled)?;
        }
    } else if heif {
        let source = preview::heif::Photo::open(path).map_err(|e|format!("{e:#}"))?;
        if control.is_some() && !cancelled() && edge<=MAX_EDGE {
            if let Some(pic) = source.embedded() { preview(pic); }
        }
        if cancelled() {return Err("Cancelled".into());}
        let default_control;
        let ctrl = match control {
            Some(c) => c,
            None => { default_control=preview::heif::DecodeControl::new(); &default_control }
        };
        out.photo=true;
        out.picture=Some(source.render(edge,ctrl).map_err(|e|format!("{e:#}"))?);
    } else if matches!(ext,"psd"|"psb") || raw {
        if raw || matches!(ext,"psd"|"psb"){
            let data = if raw { prefix(path,16*MIB)? } else {
                super::photoshop::header(path).map_err(|e| e.to_string())?
            };
            let jpeg = if raw {
                embedded(&data)
            } else if let Some(layout) = super::photoshop::layout(&data, &mut out.details) {
                out.picture = super::photoshop::composite(path, &layout, edge, &cancelled);
                out.photo = out.picture.is_some();
                layout.thumbnail.map(|r| &data[r])
            } else { None };
            if let Some(jpeg) = jpeg.filter(|_| out.picture.is_none() && !cancelled()) {
                out.picture = raster(jpeg, edge, &cancelled).ok().flatten();
                if let Some(pic) = &out.picture {
                    out.details.push(format!("Embedded preview {} × {}", pic.size.0, pic.size.1));
                }
            }
        }
        #[cfg(windows)]
        if out.picture.is_none() && !cancelled(){
            if let Ok(Some(b))=fldr_win_space::quick_view::bitmap(path,edge){
                out.photo=true;
                out.picture=Some(Picture{rgba:b.rgba,original:b.original,size:b.size,exif:vec![]});
            }
        }
    } else if matches!(ext,"docx"|"xlsx"|"xls"|"pptx"|"ods"|"csv"|"tsv"){
        office(v,ext,&mut out)?;
    } else if matches!(ext,"glb"|"stl"|"obj") && v.bytes<=8*MIB {
        if let Some((rgba,w,h))=preview::model_thumbnail(path,edge.min(1024)){
            out.picture=Some(Picture{rgba,size:(w,h),original:(w,h),exif:vec![]});
        }
    } else if crate::fs::archive::is_archive_path(path) {
        if v.bytes>128*MIB {return Err("Archive exceeds preview limit".into());}
        if let Some(provider)=crate::fs::archive::open(path) {
            let items=provider.list(Path::new("")).map_err(|e|e.to_string())?;
            out.details.push(format!("{} root entries",items.len()));
            if items.iter().all(|e|e.kind()==fldr_model::file_entry::FileKind::File && e.size().is_some()){
                let bytes=items.iter().fold(0u64,|n,e|n.saturating_add(e.size().unwrap_or_default()));
                out.details.push(format!("{} unpacked",crate::util::display::format_size(bytes)));
            }
            out.reading=Some(Reading::Plain(items.iter().take(200).map(|e|e.name.chars().take(400).collect::<String>()).collect::<Vec<_>>().join("\n")));
            if items.len()>200 {out.details.push("First 200 shown".into());}
        }
    } else if preview_cache::is_audio_ext(ext) {
        out.audio=true;
        if v.bytes<=128*MIB {
            // Only embedded art. Folder cover discovery would read siblings,
            // potentially hydrating unrelated cloud placeholders.
            use lofty::prelude::{Accessor, AudioFile, TaggedFileExt};
            if let Ok(file) = lofty::read_from_path(path) {
                if let Some(tag) = file.primary_tag().or_else(||file.first_tag()) {
                    out.details.extend([tag.artist(),tag.title(),tag.album()].into_iter().flatten()
                        .map(|s|s.chars().take(100).collect::<String>()));
                    if let Some(art)=tag.pictures().first().filter(|art|art.data().len()<=8*1024*1024) {
                        out.picture=raster(art.data(),edge.min(1024),&cancelled).ok().flatten();
                    }
                }
                let props=file.properties();
                let seconds=props.duration().as_secs();
                if seconds>0 { out.details.push(format!("{}:{:02}",seconds/60,seconds%60)); }
                if let Some(rate)=props.sample_rate(){out.details.push(format!("{rate} Hz"));}
                if let Some(rate)=props.audio_bitrate(){out.details.push(format!("{rate} kbps"));}
            }
        }
    } else if matches!(ext,"txt"|"md"|"markdown"|"rst"|"ini"|"env"|"toml"|"yml"|"yaml"|"log"|"bat"|"ps1"|"rtf"|"conf"|"cfg"|"properties"|"tex"|"sql"|"xml"|"jsonl"|"srt"|"") || !matches!(syntax::detect_lang(ext), syntax::LangKind::Plain) {
        read_text(v,ext,&mut out)?;
    }
    if cancelled(){return Err("Cancelled".into());}
    if out.photo {
        if let Some(pic) = &out.picture {
            if pic.original != pic.size || matches!(ext, "psd" | "psb") {
                out.details.push(format!("Preview {} × {}", pic.size.0, pic.size.1));
            }
        }
    }
    if out.photo && !matches!(ext, "psd" | "psb") {
        if let Some(pic)=&out.picture {
            let (w,h)=pic.original;
            out.details.insert(0,format!("{w} × {h} · {:.1} MP",w as f64*h as f64/1_000_000.));
            for key in ["Depth","ICC","Model","LensModel","FocalLength","FNumber","ExposureTime","PhotographicSensitivity","ISOSpeedRatings","DateTimeOriginal"] {
                if let Some((_,value))=pic.exif.iter().find(|(k,_)|k==key){
                    let prefix=if key.starts_with("ISO") || key=="PhotographicSensitivity" {"ISO "} else {""};
                    out.details.push(format!("{prefix}{}",value.trim_matches('"').chars().take(90).collect::<String>()));
                }
            }
        }
    }
    #[cfg(windows)]
    if raw || out.audio || (preview_cache::is_video_ext(ext) && out.reading.is_none()){
        for (name,label,value) in fldr_win_space::metadata::named_properties(path){
            if out.audio && v.bytes <= 128*MIB && name != "System.Audio.Format" { continue; }
            if matches!(name.as_str(), "System.Video.Compression" | "System.Audio.Format") {
                if let Some(codec) = codec_name(&name, &value) {
                    out.details.push(codec);
                }
                continue;
            }
            if matches!(name.as_str(),
                "System.Video.FrameWidth" | "System.Video.FrameHeight" | "System.Media.Duration" |
                "System.Video.FrameRate" | "System.Video.Compression" | "System.Video.EncodingBitrate" |
                "System.Audio.EncodingBitrate" | "System.Audio.SampleRate" | "System.Audio.Format" |
                "System.Photo.CameraModel" | "System.Photo.LensModel" | "System.Photo.ISOSpeed" |
                "System.Photo.ExposureTime" | "System.Photo.FNumber" | "System.Photo.FocalLength" |
                "System.Photo.DateTaken" | "System.Image.Dimensions" | "System.Image.BitDepth"
            ) {
                out.details.push(format!("{label} {}",value.chars().take(90).collect::<String>()));
            }
        }
    }
    Ok(out)
}

#[cfg(windows)]
fn codec_name(name: &str, value: &str) -> Option<String> {
    let clean: String = value.chars().filter(|c| !matches!(*c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')).collect();
    let id = clean.trim().trim_matches(['{', '}', '(', ')']).to_ascii_uppercase();
    let Some(tag) = id.strip_suffix("-0000-0010-8000-00AA00389B71") else {
        return (!id.is_empty() && !id.starts_with("MF") && !(id.len()==36 && id.contains('-')))
            .then(|| clean.trim().chars().take(40).collect());
    };
    Some(match (name, tag) {
        ("System.Video.Compression", "34363248" | "31435641" | "31637661") => "H.264",
        ("System.Video.Compression", "43564548" | "31637668" | "31766568") => "HEVC",
        ("System.Video.Compression", "30395056") => "VP9",
        ("System.Video.Compression", "30385056") => "VP8",
        ("System.Video.Compression", "31305641") => "AV1",
        ("System.Video.Compression", "47504A4D") => "MJPEG",
        ("System.Audio.Format", "00001610" | "000000FF") => "AAC",
        ("System.Audio.Format", "00000055") => "MP3",
        ("System.Audio.Format", "00000001") => "PCM",
        ("System.Audio.Format", "0000F1AC") => "FLAC",
        _ => return None,
    }.into())
}
