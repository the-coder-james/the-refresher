//! Sign and install an `.ipa` with an Apple ID: the Sideloadly-style path for
//! Windows and Linux (or a Mac without Xcode). Built on `isideload` for Apple's
//! developer services and `idevice` for talking to the phone via usbmuxd.
//!
//! Unlike `isideload`'s high-level `Sideloader`, this **keeps the app's
//! bundle ID**. That one appends the team ID, which would install a second
//! copy beside the app instead of upgrading it, leaving its data behind. It
//! also never revokes certificates: a free account allows only a couple of
//! development certificates, and one of them belongs to Xcode on your Mac.

use std::future::Ready;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use idevice::usbmuxd::{Connection, UsbmuxdAddr, UsbmuxdConnection, UsbmuxdDevice};
use isideload::anisette::remote_v3::{DEFAULT_ANISETTE_V3_URL, RemoteV3AnisetteProvider};
use isideload::auth::apple_account::{AppleAccount, TwoFactorCallbackParams, TwoFactorCallbackResponse};
use isideload::dev::app_ids::AppIdsApi;
use isideload::dev::developer_session::DeveloperSession;
use isideload::dev::devices::DevicesApi;
use isideload::dev::teams::{DeveloperTeam, TeamsApi};
use isideload::sideload::application::Application;
use isideload::sideload::builder::{ExtensionsBehavior, MaxCertsBehavior};
use isideload::sideload::cert_identity::CertificateIdentity;
use isideload::sideload::{install, sign};
use isideload::util::callbacks::MaxCertsCallbackBox;
use isideload::util::device::IdeviceInfo;
use isideload::util::keyring_storage::KeyringStorage;
use isideload::util::storage::SideloadingStorage;

mod unpack;

pub use isideload::auth::apple_account::{TrustedNumber, TwoFactorCallbackParams as TwoFactorParams};

/// Keyring service for the password, anisette state and signing key.
pub const SERVICE: &str = "ios-app-auto-refresher";
/// Name on the development certificate this tool creates.
pub const MACHINE_NAME: &str = "ios-app-auto-refresher";

fn storage() -> KeyringStorage {
    KeyringStorage::new(SERVICE.to_string())
}

fn password_key(email: &str) -> String {
    format!("apple-id-password:{email}")
}

trait IntoAnyhow<T> {
    fn ah(self) -> Result<T>;
}
impl<T> IntoAnyhow<T> for std::result::Result<T, rootcause::Report> {
    fn ah(self) -> Result<T> {
        self.map_err(|e| anyhow!("{e}"))
    }
}

// ------------------------------------------------------------- password ----

pub fn save_password(email: &str, password: &str) -> Result<()> {
    storage()
        .store(&password_key(email), password)
        .ah()
        .context("saving the password to the OS keychain")
}

pub fn load_password(email: &str) -> Result<Option<String>> {
    Ok(storage().retrieve(&password_key(email)).ah()?.filter(|p| !p.is_empty()))
}

pub fn forget_password(email: &str) -> Result<()> {
    storage().delete(&password_key(email)).ah()
}

// ------------------------------------------------------------------ 2FA ----

/// What a front-end answers when Apple asks for a second factor.
pub enum TwoFactorReply {
    Code(String),
    /// Text the code to this trusted number id instead.
    Sms(u32),
    Abort,
}

/// Called when Apple needs a 2FA code. Return `Abort` when no one is there
/// to answer (scheduled runs). That fails the login with a clear message.
pub type TwoFactorPrompt = Arc<dyn Fn(&TwoFactorCallbackParams) -> TwoFactorReply + Send + Sync>;

pub fn non_interactive() -> TwoFactorPrompt {
    Arc::new(|_| TwoFactorReply::Abort)
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the async runtime")
}

async fn login(
    email: &str,
    password: &str,
    prompt: TwoFactorPrompt,
    anisette_url: Option<&str>,
) -> Result<(AppleAccount, DeveloperSession)> {
    let _ = isideload::init();
    let url = anisette_url.filter(|u| !u.trim().is_empty()).unwrap_or(DEFAULT_ANISETTE_V3_URL);
    if !url.starts_with("https://") {
        bail!("anisette_url must be an https:// URL (got {url})");
    }
    let anisette = RemoteV3AnisetteProvider::new(url, Box::new(storage()), "0".to_string()).ah()?;
    let cb = move |params: TwoFactorCallbackParams| {
        let reply = prompt(&params);
        async move {
            Ok(match reply {
                TwoFactorReply::Code(c) => TwoFactorCallbackResponse::SubmitCode(c),
                TwoFactorReply::Sms(id) => TwoFactorCallbackResponse::SendSms(id),
                TwoFactorReply::Abort => TwoFactorCallbackResponse::Abort,
            })
        }
    };
    let mut account = AppleAccount::builder(email)
        .anisette_provider(anisette)
        .login(password, cb)
        .await
        .ah()
        .context("Apple ID sign-in failed (if this is a scheduled run, run `refresher login` once interactively)")?;
    let session = DeveloperSession::from_account(&mut account).await.ah()?;
    Ok((account, session))
}

async fn pick_team(session: &mut DeveloperSession, wanted: Option<&str>) -> Result<DeveloperTeam> {
    let teams = session.list_teams().await.ah()?;
    match wanted.filter(|w| !w.is_empty() && !w.eq_ignore_ascii_case("auto")) {
        Some(id) => teams
            .into_iter()
            .find(|t| t.team_id == id)
            .ok_or_else(|| anyhow!("this Apple ID has no team {id}")),
        None => teams
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("this Apple ID has no developer team")),
    }
}

/// Sign in (answering 2FA through `prompt`) and return the team ID. Used by
/// `refresher login` to verify credentials and to trust this machine once.
/// `anisette_url`: `None` uses isideload's default server.
pub fn verify_login(email: &str, password: &str, prompt: TwoFactorPrompt, anisette_url: Option<&str>) -> Result<String> {
    runtime()?.block_on(async {
        let (_account, mut session) = login(email, password, prompt, anisette_url).await?;
        Ok(pick_team(&mut session, None).await?.team_id)
    })
}

// -------------------------------------------------------------- devices ----

#[derive(Debug, Clone)]
pub struct UsbDevice {
    pub udid: String,
    pub name: String,
    /// `USB` or `Wi-Fi`.
    pub transport: String,
}

async fn usbmuxd_devices() -> Result<Vec<UsbmuxdDevice>> {
    let mut mux = UsbmuxdConnection::default().await.map_err(|e| {
        anyhow!(
            "can't reach usbmuxd ({e}). On Windows install Apple Devices / iTunes (Apple Mobile Device Service); \
             on Linux install and start `usbmuxd`."
        )
    })?;
    mux.get_devices().await.map_err(|e| anyhow!("{e}"))
}

fn transport(c: &Connection) -> &'static str {
    match c {
        Connection::Usb => "USB",
        Connection::Network(_) => "Wi-Fi",
        Connection::Unknown(_) => "unknown",
    }
}

/// Phones usbmuxd can reach right now, with names from lockdown. Devices that
/// show up on both USB and Wi-Fi are listed once, USB first.
pub fn list_devices() -> Result<Vec<UsbDevice>> {
    runtime()?.block_on(async {
        let mut raw = usbmuxd_devices().await?;
        raw.sort_by_key(|d| !matches!(d.connection_type, Connection::Usb));
        let mut out: Vec<UsbDevice> = vec![];
        for d in raw {
            if out.iter().any(|o| o.udid == d.udid) {
                continue;
            }
            let provider = d.to_provider(UsbmuxdAddr::default(), "refresher");
            let name = IdeviceInfo::from_device(&provider)
                .await
                .map(|i| i.name)
                .unwrap_or_else(|_| "?".into());
            out.push(UsbDevice {
                udid: d.udid.clone(),
                name,
                transport: transport(&d.connection_type).into(),
            });
        }
        Ok(out)
    })
}

async fn select_device(selector: &str) -> Result<UsbmuxdDevice> {
    let mut raw = usbmuxd_devices().await?;
    raw.sort_by_key(|d| !matches!(d.connection_type, Connection::Usb));
    if raw.is_empty() {
        bail!("no iPhone is connected — plug it in (or enable Wi-Fi sync), unlock it, and tap Trust");
    }
    if selector.is_empty() || selector.eq_ignore_ascii_case("auto") {
        return Ok(raw.remove(0));
    }
    for d in &raw {
        if d.udid == selector {
            return Ok(d.clone());
        }
        let provider = d.to_provider(UsbmuxdAddr::default(), "refresher");
        if IdeviceInfo::from_device(&provider).await.is_ok_and(|i| i.name == selector) {
            return Ok(d.clone());
        }
    }
    bail!("no connected iPhone matches '{selector}'")
}

// -------------------------------------------------------------- install ----

#[derive(Debug, Clone)]
pub struct Installed {
    pub udid: String,
    pub device_name: String,
    pub transport: String,
    pub bundle_id: String,
    pub version: String,
    pub team_id: String,
    pub expires: DateTime<Utc>,
}

pub struct InstallRequest<'a> {
    pub ipa: &'a Path,
    /// `None` uses isideload's default anisette server.
    pub anisette_url: Option<&'a str>,
    pub email: &'a str,
    pub password: &'a str,
    pub team_id: Option<&'a str>,
    pub device: &'a str,
    pub prompt: TwoFactorPrompt,
}

/// Sign `ipa` for the phone under the Apple ID's team, keeping its bundle
/// ID, and install it (an in-place upgrade; nothing is uninstalled).
pub fn install_ipa(req: InstallRequest, log: &(dyn Fn(&str) + Sync)) -> Result<Installed> {
    runtime()?.block_on(install_inner(req, log))
}

async fn install_inner(req: InstallRequest<'_>, log: &(dyn Fn(&str) + Sync)) -> Result<Installed> {
    let dev = select_device(req.device).await?;
    let provider = dev.to_provider(UsbmuxdAddr::default(), "refresher");
    let info = IdeviceInfo::from_device(&provider)
        .await
        .ah()
        .context("couldn't talk to the phone — unlock it and tap Trust if asked")?;
    log(&format!(
        "device {} ({}, {})",
        info.name,
        info.udid,
        transport(&dev.connection_type)
    ));

    log("signing in to Apple");
    let (_account, mut session) = login(req.email, req.password, req.prompt.clone(), req.anisette_url).await?;
    let team = pick_team(&mut session, req.team_id).await?;
    log(&format!("team {}", team.team_id));

    session
        .ensure_device_registered(&team, &info.name, &info.udid, None)
        .await
        .ah()
        .context("registering the phone with the team")?;

    let store = storage();
    let cert = CertificateIdentity::retrieve::<MaxCertsCallbackBox>(
        MACHINE_NAME,
        req.email,
        &mut session,
        &team,
        &store,
        &MaxCertsBehavior::Error,
    )
    .await
    .ah()
    .context(
        "getting a development certificate. A free Apple ID allows only a few; this tool won't revoke \
         another machine's (e.g. Xcode's). Revoke an unused one at developer.apple.com, then retry",
    )?;

    log("unpacking the IPA");
    // Unpack with a fixed zip version into a private temp dir (see unpack.rs);
    // isideload then works on the folder and never touches the archive.
    let unpacked = unpack::unpack_ipa(req.ipa)?;
    let mut app = Application::new(unpacked.app.clone()).ah()?;
    let bundle_id = app
        .bundle
        .bundle_identifier()
        .map(str::to_string)
        .ok_or_else(|| anyhow!("the app has no bundle identifier"))?;
    if !app.bundle.app_extensions().is_empty() {
        log("note: app extensions will be signed with the main app's profile");
    }

    // Reuses the App ID Xcode (or an earlier run) registered for this exact
    // bundle ID; registers it only if the team doesn't have it yet.
    let app_ids = app
        .register_app_ids(&ExtensionsBehavior::ReuseMain, &mut session, &team)
        .await
        .ah()
        .context("registering the App ID")?;
    let main_id = app_ids
        .iter()
        .find(|a| a.identifier == bundle_id)
        .ok_or_else(|| anyhow!("App ID {bundle_id} wasn't registered"))?
        .clone();
    let profile = session
        .download_team_provisioning_profile(&team, &main_id, None)
        .await
        .ah()
        .context("downloading the provisioning profile")?;
    let expires: DateTime<Utc> = std::time::SystemTime::from(profile.date_expire).into();

    let parsed = apple_codesign_profile_entitlements(profile.encoded_profile.as_ref())?;
    let mut extension_profiles = app
        .bundle
        .app_extensions()
        .iter()
        .map(|ext| {
            (
                ext.bundle_identifier().unwrap_or_default().to_string(),
                profile.clone(),
                parsed.clone(),
            )
        })
        .collect::<Vec<_>>();

    log("signing");
    sign::sign(
        &mut app,
        &cert,
        &profile,
        &mut extension_profiles,
        &None,
        &team,
        None::<fn(f32) -> Ready<()>>,
    )
    .await
    .ah()
    .context("signing the app")?;

    let signed: PathBuf = app.bundle.bundle_dir.clone();
    let version = read_version(&signed);
    log(&format!("installing {bundle_id} {version}"));
    install::install_app(&provider, &signed, |_| {})
        .await
        .ah()
        .context("install refused — a copy signed by another team may be on the phone; it is NOT removed automatically")?;
    let _ = std::fs::remove_dir_all(&signed);

    Ok(Installed {
        udid: info.udid,
        device_name: info.name,
        transport: transport(&dev.connection_type).into(),
        bundle_id,
        version,
        team_id: team.team_id,
        expires,
    })
}

/// Entitlements dictionary from a profile, for extension bundles.
fn apple_codesign_profile_entitlements(encoded: &[u8]) -> Result<plist::Dictionary> {
    let start = encoded
        .windows(5)
        .position(|w| w == b"<?xml")
        .ok_or_else(|| anyhow!("profile has no plist"))?;
    let end_tag = b"</plist>";
    let end = encoded[start..]
        .windows(end_tag.len())
        .position(|w| w == end_tag)
        .ok_or_else(|| anyhow!("profile plist is unterminated"))?
        + start
        + end_tag.len();
    let v = plist::Value::from_reader_xml(&encoded[start..end])?;
    Ok(v.as_dictionary()
        .and_then(|d| d.get("Entitlements"))
        .and_then(|e| e.as_dictionary())
        .cloned()
        .unwrap_or_default())
}

fn read_version(app: &Path) -> String {
    plist::Value::from_file(app.join("Info.plist"))
        .ok()
        .and_then(|v| {
            let d = v.as_dictionary()?;
            let s = |k: &str| d.get(k).and_then(|v| v.as_string()).unwrap_or_default().to_string();
            Some(format!("{} ({})", s("CFBundleShortVersionString"), s("CFBundleVersion")))
        })
        .unwrap_or_default()
}

// ------------------------------------------------------------- listing -----

/// An app on the phone, from installation_proxy.
#[derive(Debug, Clone)]
pub struct PhoneApp {
    pub bundle_id: String,
    pub name: String,
    pub version: String,
    pub build: String,
    /// Signed with a development certificate (sideloaded), as opposed to
    /// the App Store.
    pub developer_signed: bool,
}

/// User-installed apps on the selected phone, via usbmuxd.
pub fn installed_apps(selector: &str) -> Result<(UsbDevice, Vec<PhoneApp>)> {
    use idevice::IdeviceService;
    use idevice::installation_proxy::InstallationProxyClient;
    runtime()?.block_on(async {
        let dev = select_device(selector).await?;
        let provider = dev.to_provider(UsbmuxdAddr::default(), "refresher");
        let name = IdeviceInfo::from_device(&provider)
            .await
            .map(|i| i.name)
            .unwrap_or_else(|_| "?".into());
        let mut ip = InstallationProxyClient::connect(&provider)
            .await
            .map_err(|e| anyhow!("can't list apps on the phone: {e}"))?;
        let raw = ip
            .get_apps(Some("User"), None)
            .await
            .map_err(|e| anyhow!("can't list apps on the phone: {e}"))?;
        let mut apps: Vec<PhoneApp> = raw
            .into_iter()
            .map(|(bundle_id, v)| {
                let d = v.as_dictionary().cloned().unwrap_or_default();
                let s = |k: &str| d.get(k).and_then(|v| v.as_string()).unwrap_or_default().to_string();
                let display = s("CFBundleDisplayName");
                let signer = s("SignerIdentity");
                let task_allow = d
                    .get("Entitlements")
                    .and_then(|e| e.as_dictionary())
                    .and_then(|e| e.get("get-task-allow"))
                    .and_then(|v| v.as_boolean())
                    .unwrap_or(false);
                PhoneApp {
                    bundle_id,
                    name: if display.is_empty() { s("CFBundleName") } else { display },
                    version: s("CFBundleShortVersionString"),
                    build: s("CFBundleVersion"),
                    developer_signed: task_allow || signer.contains("Develop"),
                }
            })
            .collect();
        apps.sort_by_key(|a| a.name.to_lowercase());
        Ok((
            UsbDevice {
                udid: dev.udid.clone(),
                name,
                transport: transport(&dev.connection_type).into(),
            },
            apps,
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_entitlements_are_read_from_the_cms_wrapper() {
        let xml = br#"<?xml version="1.0"?><plist version="1.0"><dict><key>Entitlements</key><dict><key>get-task-allow</key><true/></dict></dict></plist>"#;
        let mut bytes = vec![0x30, 0x82, 0x01];
        bytes.extend_from_slice(xml);
        bytes.extend_from_slice(&[0xa0, 0x00]);
        let e = apple_codesign_profile_entitlements(&bytes).unwrap();
        assert_eq!(e.get("get-task-allow").and_then(|v| v.as_boolean()), Some(true));
        assert!(apple_codesign_profile_entitlements(b"no plist here").is_err());
        let no_ent = br#"<?xml version="1.0"?><plist version="1.0"><dict/></plist>"#;
        assert!(apple_codesign_profile_entitlements(no_ent).unwrap().is_empty());
    }

    #[test]
    fn small_helpers() {
        assert_eq!(password_key("a@b.c"), "apple-id-password:a@b.c");
        let params = TwoFactorParams {
            last_error: None,
            unknown: false,
            sms: false,
            numbers: vec![],
            selected_number_id: None,
        };
        assert!(matches!(non_interactive()(&params), TwoFactorReply::Abort));
        assert_eq!(transport(&Connection::Usb), "USB");
        assert_eq!(transport(&Connection::Network("10.0.0.2".parse().unwrap())), "Wi-Fi");
    }
}
