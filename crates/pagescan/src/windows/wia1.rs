//! WIA 1.0 fallback (IWiaDevMgr / IWiaItem / IWiaDataTransfer).
//!
//! Some devices never appear through the WIA 2.0 manager. Windows' built-in
//! eSCL driver for network scanners is one: IWiaDevMgr2 does not list it and
//! cannot open it (WIA_S_NO_DEVICE_AVAILABLE), while the WIA 1.0 manager
//! lists and scans it normally. Pages come back as BMP files in a temp folder.
use crate::{
    Progress, ScanOptions, Source, SourceChoice, SourceKind,
    wia::{
        CaptureState, add_page, configure_image, decode_bmp, error, guid, number, set_number,
        stopped, text, wait_for_room, write_number,
    },
};
use std::sync::{Arc, Mutex};
use windows::{
    Win32::{
        Devices::ImageAcquisition::*,
        System::{
            Com::{STGMEDIUM, TYMED_FILE, *},
            Ole::ReleaseStgMedium,
        },
    },
    core::{BSTR, Error, HRESULT, Interface, Result, implement},
};

/// HRESULT_FROM_HTTP(503): the scanner is busy.
pub(crate) const HTTP_SERVICE_UNAVAILABLE: HRESULT = HRESULT(0x801901F7u32 as i32);

fn manager() -> Result<IWiaDevMgr> {
    unsafe { CoCreateInstance(&WiaDevMgr, None, CLSCTX_LOCAL_SERVER) }
}

/// `(id, name)` of local scanners known to WIA 1.0.
pub(crate) fn device_ids() -> Result<Vec<(String, String)>> {
    let enumerator = unsafe { manager()?.EnumDeviceInfo(WIA_DEVINFO_ENUM_LOCAL as i32)? };
    let mut found = Vec::new();
    for _ in 0..100 {
        let mut storage = None;
        let mut count = 0;
        unsafe {
            enumerator.Next(1, &mut storage, &mut count)?;
        }
        if count == 0 {
            break;
        }
        let storage = storage.ok_or_else(|| error("Invalid scanner information."))?;
        if super::is_scanner_type(number(&storage, WIA_DIP_DEV_TYPE)?) {
            found.push((
                text(&storage, WIA_DIP_DEV_ID)?,
                text(&storage, WIA_DIP_DEV_NAME)?,
            ));
        }
    }
    Ok(found)
}

/// A source and how to select it.
struct Wia1Source {
    source: Source,
    item: IWiaItem,
    /// Select flatbed/feeder through the root item's document handling
    /// property (classic WIA 1.0 drivers) rather than per-item settings.
    select_on_root: bool,
}

fn children(parent: &IWiaItem, result: &mut Vec<IWiaItem>, depth: usize) -> Result<()> {
    if depth > 8 || result.len() >= 200 {
        return Err(error("Scanner source tree exceeds the supported limit."));
    }
    if unsafe { parent.GetItemType()? } & WiaItemTypeFolder as i32 == 0 {
        return Ok(());
    }
    let enumeration = unsafe { parent.EnumChildItems()? };
    loop {
        let mut item = None;
        let mut count = 0;
        unsafe {
            enumeration.Next(1, &mut item, &mut count)?;
        }
        if count == 0 {
            break;
        }
        let item = item.ok_or_else(|| error("Invalid scanner source."))?;
        result.push(item.clone());
        children(&item, result, depth + 1)?;
    }
    Ok(())
}

fn root_duplex(root: &IWiaPropertyStorage) -> bool {
    number(root, WIA_DPS_DOCUMENT_HANDLING_CAPABILITIES).is_ok_and(|n| n & DUP as i32 != 0)
}

fn sources_of(root: &IWiaItem) -> Result<Vec<Wia1Source>> {
    let root_storage: IWiaPropertyStorage = root.cast()?;
    let mut items = vec![];
    children(root, &mut items, 0)?;
    // WIA 2.0 drivers seen through WIA 1.0 usually keep their flatbed and
    // feeder items, each with a category.
    let mut result = vec![];
    for item in &items {
        let storage: IWiaPropertyStorage = item.cast()?;
        let Ok(category) = guid(&storage, WIA_IPA_ITEM_CATEGORY) else {
            continue;
        };
        let kind = if category == WIA_CATEGORY_FLATBED {
            SourceKind::Flatbed
        } else if category == WIA_CATEGORY_FEEDER {
            SourceKind::Feeder
        } else {
            continue;
        };
        result.push(Wia1Source {
            source: Source {
                // Plain IDs: through WIA 1.0 the same device may expose
                // categorized items on one run and a single item on another.
                id: kind_id(kind).into(),
                kind,
                duplex: kind == SourceKind::Feeder && root_duplex(&root_storage),
            },
            item: item.clone(),
            select_on_root: false,
        });
    }
    if !result.is_empty() {
        return Ok(result);
    }
    // Classic WIA 1.0: one image item, source chosen on the root.
    let Some(item) = items
        .into_iter()
        .find(|item| unsafe { item.GetItemType() }.is_ok_and(|t| t & WiaItemTypeImage as i32 != 0))
    else {
        return Ok(vec![]);
    };
    let capabilities = number(&root_storage, WIA_DPS_DOCUMENT_HANDLING_CAPABILITIES).ok();
    let has = |flag: u32| capabilities.is_none_or(|c| c & flag as i32 != 0);
    for (flag, kind) in [(FLAT, SourceKind::Flatbed), (FEED, SourceKind::Feeder)] {
        // Without the capability property, assume a plain flatbed.
        if has(flag) && (kind == SourceKind::Flatbed || capabilities.is_some()) {
            result.push(Wia1Source {
                source: Source {
                    id: kind_id(kind).into(),
                    kind,
                    duplex: kind == SourceKind::Feeder && root_duplex(&root_storage),
                },
                item: item.clone(),
                select_on_root: true,
            });
        }
    }
    Ok(result)
}

fn kind_id(kind: SourceKind) -> &'static str {
    match kind {
        SourceKind::Flatbed => "flatbed",
        SourceKind::Feeder => "feeder",
        // WIA lists no cameras; they have a listing of their own.
        SourceKind::Camera => "camera",
    }
}

fn open(device: &str) -> Result<IWiaItem> {
    unsafe { manager()?.CreateDevice(&BSTR::from(device)) }
}

pub(crate) fn sources(device: &str) -> Result<Vec<Source>> {
    Ok(sources_of(&open(device)?)?
        .into_iter()
        .map(|s| s.source)
        .collect())
}

#[implement(IWiaDataCallback)]
struct Callback {
    state: Arc<Mutex<CaptureState>>,
}

impl IWiaDataCallback_Impl for Callback_Impl {
    fn BandedDataCallback(
        &self,
        message: i32,
        _status: i32,
        percent: i32,
        _offset: i32,
        _length: i32,
        _reserved: i32,
        _res_length: i32,
        _buffer: *mut u8,
    ) -> Result<()> {
        let state = self.state.lock().map_err(|e| error(e.to_string()))?;
        if stopped(&state).is_some() {
            // S_FALSE asks WIA to stop the transfer.
            return Err(Error::from_hresult(HRESULT(1)));
        }
        state.activity.touch();
        if message as u32 == IT_MSG_STATUS {
            let _ = state
                .progress
                .send(Progress::Percent(percent.clamp(0, 100)));
        }
        Ok(())
    }
}

/// Transfer one page to a temp BMP file and read it back.
fn transfer_page(transfer: &IWiaDataTransfer, callback: &IWiaDataCallback) -> Result<Vec<u8>> {
    let mut medium = STGMEDIUM {
        tymed: TYMED_FILE.0 as u32,
        ..Default::default()
    };
    let result = unsafe { transfer.idtGetData(&mut medium, callback) };
    let file = unsafe { medium.u.lpszFileName };
    let bytes = if result.is_ok() && !file.is_null() {
        unsafe { file.to_string() }
            .map_err(|e| error(e.to_string()))
            .and_then(|path| {
                // Bounded while reading, so a file that grows is still capped.
                crate::decode::read_file(std::path::Path::new(&path))
                    .map_err(|e| error(e.to_string()))
            })
    } else {
        Err(error("The scanner returned no image."))
    };
    // Deletes the temp file and frees its name.
    unsafe { ReleaseStgMedium(&mut medium) };
    result?;
    bytes
}

/// The feeder's "document handling select" value. Most drivers take FEEDER
/// plus DUPLEX for two sides; the HP eSCL driver lists DUPLEX alone and
/// rejects the sum with E_INVALIDARG, so the driver's own list decides.
fn feeder_select(root: &IWiaPropertyStorage, duplex: bool) -> u32 {
    let wanted: &[u32] = if duplex {
        &[FEEDER | DUPLEX, DUPLEX]
    } else {
        &[FEEDER]
    };
    if let Ok(Some((false, values))) = super::allowed(root, WIA_DPS_DOCUMENT_HANDLING_SELECT)
        && let Some(found) = wanted.iter().find(|w| values.contains(&(**w as i32)))
    {
        return *found;
    }
    wanted[0]
}

pub(crate) fn scan(options: &ScanOptions, state: &Arc<Mutex<CaptureState>>) -> Result<()> {
    super::debug("scanning through WIA 1.0");
    let root = open(&options.device)?;
    let root_storage: IWiaPropertyStorage = root.cast()?;
    let sources = sources_of(&root)?;
    let chosen = match &options.source {
        SourceChoice::Auto if options.duplex => sources
            .iter()
            .find(|s| s.source.kind == SourceKind::Feeder && s.source.duplex)
            .or_else(|| {
                sources
                    .iter()
                    .find(|s| s.source.kind == SourceKind::Flatbed)
            })
            .or_else(|| sources.first()),
        SourceChoice::Auto => sources
            .iter()
            .find(|s| s.source.kind == SourceKind::Flatbed)
            .or_else(|| sources.first()),
        SourceChoice::Flatbed => sources
            .iter()
            .find(|s| s.source.kind == SourceKind::Flatbed),
        SourceChoice::Feeder => sources.iter().find(|s| s.source.kind == SourceKind::Feeder),
        SourceChoice::Id(id) => sources
            .iter()
            .find(|s| s.source.id.eq_ignore_ascii_case(id)),
    }
    .ok_or_else(|| error("The scanner does not have the requested source."))?;
    if options.duplex && !chosen.source.duplex {
        return Err(error(
            "The selected source does not support two-sided scanning.",
        ));
    }
    let feeder = chosen.source.kind == SourceKind::Feeder;
    // A source that only turned out to be the feeder now: ask the printer.
    if feeder
        && !super::wants_feeder(options)
        && let Err(refusal) = super::check_feeder(&options.device)
    {
        let mut state = state.lock().map_err(|e| error(e.to_string()))?;
        state.failure.get_or_insert(refusal.message.clone());
        return Err(Error::new(
            super::feeder_marker(refusal.kind),
            refusal.message,
        ));
    }
    let storage: IWiaPropertyStorage = chosen.item.cast()?;
    let select = if feeder {
        feeder_select(&root_storage, options.duplex)
    } else {
        FLATBED
    };
    if chosen.select_on_root {
        if feeder {
            set_number(
                &root_storage,
                WIA_DPS_DOCUMENT_HANDLING_SELECT,
                select as i32,
                "source",
            )?;
        } else {
            // Flatbed-only drivers may not have this property at all.
            let _ = write_number(
                &root_storage,
                WIA_DPS_DOCUMENT_HANDLING_SELECT,
                select as i32,
            );
        }
    } else if feeder {
        let sides = if options.duplex { DUPLEX } else { FRONT_ONLY };
        set_number(
            &storage,
            WIA_IPS_DOCUMENT_HANDLING_SELECT,
            sides as i32,
            "sides",
        )?;
    }
    // The page count is left alone: one transfer is made per page below, and
    // the eSCL class driver rejects "0 = every page" with E_INVALIDARG on the
    // first transfer.
    write_number(&storage, WIA_IPA_TYMED, TYMED_FILE.0)?;
    configure_image(&storage, options)?;
    let transfer: IWiaDataTransfer = chosen.item.cast()?;
    let callback: IWiaDataCallback = Callback {
        state: state.clone(),
    }
    .into();
    // Only for the eSCL class driver, which scans the flatbed when the
    // feeder is empty instead of saying so.
    let mut guard = super::is_escl(&options.device).then(crate::common::feedguard::FeedGuard::new);
    loop {
        // A cancel, timeout or abandon while waiting for room in the caller's queue must not start another sheet:
        // the driver can feed one before its first callback could refuse it.
        if let Some(stop) = stopped(&*state.lock().map_err(|e| error(e.to_string()))?) {
            return Err(stop);
        }
        if state.lock().map_err(|e| error(e.to_string()))?.total() >= crate::MAXIMUM_PAGES {
            return Err(error(format!(
                "The scan reached {} pages.",
                crate::MAXIMUM_PAGES
            )));
        }
        let mut attempt = 0;
        let result = loop {
            let result = transfer_page(&transfer, &callback);
            // Network scanners answer HTTP 503 for a few seconds after a scan.
            match &result {
                Err(e) if e.code() == HTTP_SERVICE_UNAVAILABLE && attempt < 5 => {
                    attempt += 1;
                    // In short steps, so a cancel is not kept waiting.
                    if !super::wait_unless_stopped(state, std::time::Duration::from_secs(3)) {
                        break result;
                    }
                }
                _ => break result,
            }
        };
        let bytes = match result {
            Ok(bytes) => bytes,
            Err(e) => {
                let state = state.lock().map_err(|e| error(e.to_string()))?;
                if let Some(stop) = stopped(&state) {
                    return Err(stop);
                }
                // A feeder that runs out after some pages is done.
                if feeder && e.code() == WIA_ERROR_PAPER_EMPTY && state.total() > 0 {
                    return Ok(());
                }
                return Err(e);
            }
        };
        // A transfer stopped by the callback (S_FALSE) comes back as success
        // with a half-written file: report why it stopped, not a bad page.
        let page = match decode_bmp(&bytes) {
            Ok(page) => page,
            Err(e) => {
                let state = state.lock().map_err(|e| error(e.to_string()))?;
                return Err(stopped(&state).unwrap_or(e));
            }
        };
        drop(bytes);
        // A driver that cannot say its feeder is empty scans the flatbed
        // instead: blank pages, or the same page again. End the feed there.
        if let Some(guard) = guard.as_mut()
            && feeder
            && !guard.accept(&page)
        {
            // Normally the end of the job: the paper ran out and the driver
            // went on to the flatbed. If the printer still reports paper in
            // the feeder, the job was cut short, which must not look complete.
            if super::feeder_still_loaded(&options.device) {
                return Err(error(
                    "The scan stopped early: the scanner still reports paper in the feeder, but sent a blank or repeated page.",
                ));
            }
            return Ok(());
        }
        add_page(&mut *state.lock().map_err(|e| error(e.to_string()))?, page)?;
        if !feeder {
            return Ok(());
        }
        wait_for_room(state);
    }
}
