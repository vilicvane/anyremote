//! Enumerates registered Media Foundation hardware H.264 encoder activation objects.
//! No encoder is activated, configured or supplied with frames by this probe.

use std::ptr;

use serde_json::{Map, Value, json};
use windows::{
    Win32::{
        Foundation::RPC_E_CHANGED_MODE,
        Media::MediaFoundation::{
            IMFActivate, MF_VERSION, MFMediaType_Video, MFSTARTUP_FULL, MFShutdown, MFStartup,
            MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
            MFT_ENUM_HARDWARE_URL_Attribute, MFT_ENUM_HARDWARE_VENDOR_ID_Attribute,
            MFT_FRIENDLY_NAME_Attribute, MFT_REGISTER_TYPE_INFO, MFT_TRANSFORM_CLSID_Attribute,
            MFTEnumEx, MFVideoFormat_H264,
        },
        System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize},
    },
    core::{Error, GUID},
};

/// Reports registry/driver-advertised MFT availability, not successful encoding.
/// Call on an application thread, never on a Media Foundation work-queue thread.
pub fn snapshot() -> Value {
    let mut result = json!({
        "api": "MFTEnumEx",
        "category": "MFT_CATEGORY_VIDEO_ENCODER",
        "output_subtype": "H264",
        "input_type_filter": null,
        "flags": ["HARDWARE", "SORTANDFILTER"],
        "encoders": [],
        "encoder_activated": false,
        "frames_encoded": 0,
        "scope": "Registered hardware MFTs advertising H.264 output. No profile, chroma format, throughput, GPU texture path or successful encoding has been verified. An empty list does not rule out vendor-specific encoding APIs.",
    });

    unsafe {
        let initialized = CoInitializeEx(None, COINIT_MULTITHREADED);
        if initialized.is_err() && initialized != RPC_E_CHANGED_MODE {
            result["error"] = error_value("CoInitializeEx", &Error::from_hresult(initialized));
            return result;
        }
        // A pre-existing STA apartment is enough for attribute-only enumeration.
        // Balance only this function's successful initialization, including S_FALSE.
        let _com = ComScope(initialized.is_ok());
        result["com_apartment"] = json!(if initialized == RPC_E_CHANGED_MODE {
            "existing_apartment"
        } else {
            "mta"
        });

        if let Err(error) = MFStartup(MF_VERSION, MFSTARTUP_FULL) {
            result["error"] = error_value("MFStartup", &error);
            return result;
        }
        let mut mf = MfScope(true);
        match enumerate() {
            Ok(entries) => {
                result["enumeration_succeeded"] = json!(true);
                result["count"] = json!(entries.len());
                result["encoders"] = json!(entries);
            }
            Err(error) => {
                result["enumeration_succeeded"] = json!(false);
                result["error"] = error;
            }
        }
        // enumerate() releases every activation object and its array before this.
        if let Err(error) = mf.shutdown() {
            result["shutdown_error"] = error_value("MFShutdown", &error);
        }
    }

    result
}

fn enumerate() -> std::result::Result<Vec<Value>, Value> {
    let output_type = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let mut activations = ActivationArray {
        pointer: ptr::null_mut(),
        count: 0,
    };
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&output_type),
            &mut activations.pointer,
            &mut activations.count,
        )
        .map_err(|error| error_value("MFTEnumEx", &error))?;

        if activations.count != 0 && activations.pointer.is_null() {
            return Err(
                json!({ "stage": "MFTEnumEx", "message": "Nonzero count with a null activation array" }),
            );
        }

        let mut entries = Vec::with_capacity(activations.count as usize);
        for index in 0..activations.count as usize {
            let activation = &*activations.pointer.add(index);
            entries.push(match activation {
                Some(activation) => activation_attributes(index, activation),
                None => json!({ "index": index, "error": "Null IMFActivate entry" }),
            });
        }
        Ok(entries)
    }
}

fn activation_attributes(index: usize, activation: &IMFActivate) -> Value {
    let mut entry = Map::new();
    let mut attribute_errors = Map::new();
    entry.insert("index".into(), json!(index));

    for (name, key) in [
        ("friendly_name", MFT_FRIENDLY_NAME_Attribute),
        ("hardware_url", MFT_ENUM_HARDWARE_URL_Attribute),
        ("hardware_vendor_id", MFT_ENUM_HARDWARE_VENDOR_ID_Attribute),
    ] {
        match string_attribute(activation, &key) {
            Ok(value) => {
                entry.insert(name.into(), json!(value));
            }
            Err(error) => {
                entry.insert(name.into(), Value::Null);
                attribute_errors
                    .insert(name.into(), error_value("IMFAttributes::GetString", &error));
            }
        }
    }
    match unsafe { activation.GetGUID(&MFT_TRANSFORM_CLSID_Attribute) } {
        Ok(clsid) => {
            entry.insert("transform_clsid".into(), json!(format!("{clsid:?}")));
        }
        Err(error) => {
            entry.insert("transform_clsid".into(), Value::Null);
            attribute_errors.insert(
                "transform_clsid".into(),
                error_value("IMFAttributes::GetGUID", &error),
            );
        }
    }
    if !attribute_errors.is_empty() {
        // Optional attributes may be absent; retain the original HRESULT for diagnosis.
        entry.insert("attribute_errors".into(), Value::Object(attribute_errors));
    }
    Value::Object(entry)
}

fn string_attribute(activation: &IMFActivate, key: &GUID) -> windows::core::Result<String> {
    unsafe {
        let length = activation.GetStringLength(key)?;
        let mut buffer = vec![0_u16; length as usize + 1];
        let mut returned = 0;
        activation.GetString(key, &mut buffer, Some(&mut returned))?;
        // The returned length excludes the terminating NUL.
        Ok(String::from_utf16_lossy(
            &buffer[..(returned as usize).min(buffer.len())],
        ))
    }
}

fn error_value(stage: &str, error: &Error) -> Value {
    json!({
        "stage": stage,
        "hresult": format!("0x{:08X}", error.code().0 as u32),
        "message": error.to_string(),
    })
}

struct ActivationArray {
    pointer: *mut Option<IMFActivate>,
    count: u32,
}

impl Drop for ActivationArray {
    fn drop(&mut self) {
        if !self.pointer.is_null() {
            unsafe {
                // Drop each Option<IMFActivate> to Release its COM interface before
                // freeing the externally allocated array; Vec must not own this memory.
                for index in 0..self.count as usize {
                    ptr::drop_in_place(self.pointer.add(index));
                }
                CoTaskMemFree(Some(self.pointer.cast()));
            }
        }
    }
}

struct MfScope(bool);

impl MfScope {
    fn shutdown(&mut self) -> windows::core::Result<()> {
        if std::mem::replace(&mut self.0, false) {
            unsafe { MFShutdown() }
        } else {
            Ok(())
        }
    }
}

impl Drop for MfScope {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

struct ComScope(bool);

impl Drop for ComScope {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}
