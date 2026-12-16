//! SystemConfiguration, read through the `system-configuration` crate.
//!
//! The one `unsafe` block: a property list read from the dynamic store is
//! checked to be a dictionary (`downcast_into`), and Core Foundation
//! collections are untyped at run time; the crate types them as a
//! dictionary of strings to values and an array of strings, which is what
//! the store documents for these keys.

#![allow(unsafe_code)]

use system_configuration::core_foundation::array::CFArray;
use system_configuration::core_foundation::base::{CFType, TCFType};
use system_configuration::core_foundation::dictionary::CFDictionary;
use system_configuration::core_foundation::string::CFString;
use system_configuration::dynamic_store::{SCDynamicStore, SCDynamicStoreBuilder};
use system_configuration::network_configuration::{SCNetworkInterfaceType, get_interfaces};

use crate::{Interface, Kind, Service};

type Dict = CFDictionary<CFString, CFType>;

fn kind_of(t: &SCNetworkInterfaceType) -> Kind {
    match t {
        SCNetworkInterfaceType::IEEE80211 => Kind::Wifi,
        SCNetworkInterfaceType::Ethernet => Kind::Ethernet,
        SCNetworkInterfaceType::WWAN => Kind::Cellular,
        _ => Kind::Other,
    }
}

/// Every interface of the machine, with its kind and system name.
pub fn interfaces() -> Vec<Interface> {
    get_interfaces()
        .iter()
        .filter_map(|i| {
            let name = i.bsd_name()?.to_string();
            Some(Interface {
                kind: i.interface_type().as_ref().map_or(Kind::Other, kind_of),
                display: i
                    .display_name()
                    .map_or_else(|| name.clone(), |d| d.to_string()),
                name,
            })
        })
        .collect()
}

fn dictionary(store: &SCDynamicStore, key: &str) -> Option<Dict> {
    let plist = store.get(CFString::new(key))?;
    let untyped = plist.downcast_into::<CFDictionary>()?;
    // SAFETY: it is a dictionary (checked above); only its generic
    // parameters, which are not stored, are changed.
    Some(unsafe { Dict::wrap_under_get_rule(untyped.as_concrete_TypeRef()) })
}

fn text(d: &Dict, key: &str) -> Option<String> {
    d.find(CFString::new(key))?
        .downcast::<CFString>()
        .map(|s| s.to_string())
}

fn first(d: &Dict, key: &str) -> Option<String> {
    let value = d.find(CFString::new(key))?.downcast::<CFArray>()?;
    // SAFETY: `Addresses` is an array of strings; the crate gives it as
    // such, the elements are not otherwise read.
    let strings = unsafe { CFArray::<CFString>::wrap_under_get_rule(value.as_concrete_TypeRef()) };
    strings.get(0).map(|s| s.to_string())
}

/// The network services that are up in IPv4 (`v6` false) or IPv6, with
/// their address and router.
pub fn services(v6: bool) -> Vec<Service> {
    let Some(store) = SCDynamicStoreBuilder::new("tresse").build() else {
        return Vec::new();
    };
    let family = if v6 { "IPv6" } else { "IPv4" };
    let pattern = format!("State:/Network/Service/[^/]+/{family}");
    let Some(keys) = store.get_keys(pattern.as_str()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for key in &keys {
        let key = key.to_string();
        let Some(state) = dictionary(&store, &key) else {
            continue;
        };
        let (Some(interface), Some(address), Some(router)) = (
            text(&state, "InterfaceName"),
            first(&state, "Addresses"),
            text(&state, "Router"),
        ) else {
            continue;
        };
        let name = key
            .split('/')
            .nth(3)
            .and_then(|id| dictionary(&store, &format!("Setup:/Network/Service/{id}")))
            .and_then(|s| text(&s, "UserDefinedName"))
            .unwrap_or_default();
        out.push(Service {
            interface,
            name,
            address,
            router,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    /// Prints what this Mac reports: `cargo test -p tresse-netdb -- --ignored --nocapture`.
    #[test]
    #[ignore = "reads the machine's network database"]
    fn this_mac() {
        for i in super::interfaces() {
            println!("{i:?}");
        }
        for s in super::services(false) {
            println!("{s:?}");
        }
    }
}
