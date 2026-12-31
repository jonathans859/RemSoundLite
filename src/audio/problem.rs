//! Windows' sound errors in words. On their own they are bare numbers, which tell nobody what
//! to do; the number stays in the text for looking up.

use wasapi::WasapiError;

/// What went wrong while doing `step` ("opening it"), for the end of a sentence.
pub fn describe(step: &str, error: &WasapiError) -> String {
    match error {
        WasapiError::Windows(e) => {
            let code = e.code().0 as u32;
            match meaning(code) {
                Some(meaning) => format!("{meaning} (0x{code:08X} while {step})"),
                None => format!("Windows returned an error while {step}: {e} (0x{code:08X})"),
            }
        }
        other => format!("{other} (while {step})"),
    }
}

fn meaning(code: u32) -> Option<&'static str> {
    Some(match code {
        0x8889_0004 | 0x8889_0026 => "it isn't connected, is switched off, or was just reset by Windows",
        0x8889_0008 => "it doesn't support the sound format",
        0x8889_000A => "another program is using it exclusively",
        0x8889_000F => "Windows couldn't start it, which is usually a driver problem",
        0x8889_0010 => "the Windows Audio service isn't running",
        0x8007_0490 => "Windows doesn't know this device any more, or has no default device",
        0x8007_0005 => "Windows doesn't allow access to it; for a microphone, check Privacy & security in Windows Settings",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_device_is_named_in_words_with_its_code() {
        let error = WasapiError::Windows(windows::core::Error::from_hresult(windows::core::HRESULT(0x8889_0004_u32 as i32)));
        let text = describe("opening it", &error);
        assert_eq!(text, "it isn't connected, is switched off, or was just reset by Windows (0x88890004 while opening it)");
    }
}
