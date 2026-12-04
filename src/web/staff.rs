//! What templates and scripts need to show staff tools: the `staff` template
//! variable, the JSON data blob read by the staff scripts, and per-target
//! capabilities (buttons appear only for what the principal may do; the server
//! checks every request again).

use serde_json::{Map, Value, json};

use super::{
    AppState,
    authz::{Action, Principal, Target, Via, authorize, may},
    seo::ld_script,
};
use crate::db::{galleries::Gallery, users::Role};

/// Messages under this prefix are sent to the staff scripts (without it).
const SCRIPT_PREFIX: &str = "staff.js.";

/// What the principal may do to a gallery.
pub fn gallery_caps(s: &AppState, p: &Principal, gallery: &Gallery) -> Value {
    let on = |action| authorize(p, action, &Target::Gallery(gallery)).is_ok();
    let edit = on(Action::Edit);
    json!({
        "edit": edit,
        "collect": on(Action::Collect),
        "upload": on(Action::Upload),
        "export": on(Action::Export),
        "delete": on(Action::Delete),
        "move": on(Action::Move),
        "enrich": edit && s.config.enrich.enabled,
    })
}

/// What the principal may do to one item (date bounds apply).
pub fn item_caps(s: &AppState, p: &Principal, gallery: &Gallery, added_at: i64) -> Value {
    let on = |action| authorize(p, action, &Target::Item { gallery, added_at }).is_ok();
    let edit = on(Action::Edit);
    json!({
        "edit": edit,
        "move": on(Action::Move),
        "delete": on(Action::Delete),
        "collect": authorize(p, Action::Collect, &Target::Gallery(gallery)).is_ok(),
        "enrich": edit && s.config.enrich.enabled,
    })
}

impl AppState {
    /// The messages of the staff scripts in `lang`, keyed without the prefix.
    fn script_labels(&self, lang: &str) -> Value {
        let mut labels = Map::new();
        if let Some(english) = self.catalogs.catalog("en") {
            for key in english.messages.keys() {
                if let Some(name) = key.strip_prefix(SCRIPT_PREFIX) {
                    labels.insert(name.to_owned(), json!(self.catalogs.t(lang, key, &[])));
                }
            }
        }
        Value::Object(labels)
    }

    /// The `staff` template variable for a request of `principal`; `page` is
    /// data of the page itself (capabilities, items) passed on to the scripts.
    pub fn staff_value(&self, lang: &str, principal: &Principal, page: Option<Value>) -> Value {
        let admin = &self.config.server.admin_path;
        let can = json!({
            "create": may(principal, Action::Create) && may(principal, Action::Collect),
            "upload": may(principal, Action::Upload) && may(principal, Action::Create),
            "jobs": may(principal, Action::Jobs),
            "admin": principal.is_admin(),
        });
        let page = page.unwrap_or(Value::Null);
        let blob = json!({
            "csrf": principal.csrf,
            "api": "/api/v1",
            "lang": lang,
            "prefix": self.site.prefix(lang),
            "admin": admin,
            "user": {
                "name": principal.user.name,
                "role": principal.user.role.as_str(),
                "local": principal.via == Via::Local,
            },
            "can": can,
            "page": page,
            "labels": self.script_labels(lang),
            "limits": {
                "image_mib": self.config.archive.max_image_mib,
            },
        });
        json!({
            "name": principal.user.name,
            "admin_role": principal.user.role == Role::Admin,
            "local": principal.via == Via::Local,
            "admin": admin,
            "dashboard": format!("{admin}/"),
            "logout": format!("{admin}/logout"),
            "csrf": principal.csrf,
            "can": can,
            "page": page,
            "css": self.assets.url("css/staff.css"),
            "js": self.assets.url("js/staff.js"),
            "json": ld_script(&blob),
        })
    }
}
