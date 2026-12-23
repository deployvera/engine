// SPDX-License-Identifier: FSL-1.1-ALv2
//! The rules of the operator console's buttons, with no I/O: which scope an action needs, which
//! ones ask for the workload id to be typed, and the single place that decides a refusal. The
//! handlers (`ops_routes.rs`) call [`check`] before anything else, so a page that showed a button
//! it should not have shown still gets a 403 from the server.

use crate::access::{SHADOW_PREFIX, Scope};
use axum::http::StatusCode;
use contract::model::is_preview;

/// A button that acts on one workload through the same internal function as its `/v1` endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Deploy,
    Restart,
    Stop,
    Start,
    Rollback,
    /// Stops a queued or building release; nothing live is touched, so nothing is typed.
    Cancel,
    Delete,
}

impl Action {
    pub fn parse(name: &str) -> Option<Action> {
        [
            Action::Deploy,
            Action::Restart,
            Action::Stop,
            Action::Start,
            Action::Rollback,
            Action::Cancel,
            Action::Delete,
        ]
        .into_iter()
        .find(|action| action.name() == name)
    }

    pub fn name(self) -> &'static str {
        match self {
            Action::Deploy => "deploy",
            Action::Restart => "restart",
            Action::Stop => "stop",
            Action::Start => "start",
            Action::Rollback => "rollback",
            Action::Cancel => "cancel",
            Action::Delete => "delete",
        }
    }

    /// The scope of the matching `/v1` endpoint (`access::required_scope`).
    pub fn scope(self) -> Scope {
        match self {
            Action::Delete => Scope::Write,
            _ => Scope::Deploy,
        }
    }

    /// Stopping, rolling back and deleting are the ones that take something away.
    pub fn destructive(self) -> bool {
        matches!(self, Action::Stop | Action::Rollback | Action::Delete)
    }
}

/// What the operator typed into the confirmation box, when the action asks for one.
#[derive(Debug, Clone, Copy)]
pub enum Confirm<'a> {
    NotNeeded,
    Typed(&'a str),
}

#[derive(Debug, PartialEq, Eq)]
pub struct Refusal {
    pub status: StatusCode,
    pub why: String,
}

fn refuse(status: StatusCode, why: impl Into<String>) -> Result<(), Refusal> {
    Err(Refusal { status, why: why.into() })
}

/// Workloads of the shadow-build automation and previews of pull requests are never changed by hand.
pub fn is_automation(id: &str) -> bool {
    id.starts_with(SHADOW_PREFIX) || is_preview(id)
}

/// The one decision: automation-owned workloads first (no scope changes that), then the scope,
/// then the typed confirmation, which must be the workload id and nothing else.
pub fn check(id: &str, allowed: bool, needed: Scope, confirm: Confirm) -> Result<(), Refusal> {
    if is_preview(id) {
        return refuse(
            StatusCode::FORBIDDEN,
            format!("{id} bir PR önizlemesi; asıl uygulamanın Git sekmesinden yönetilir"),
        );
    }
    if is_automation(id) {
        return refuse(
            StatusCode::FORBIDDEN,
            format!(
                "{id} deneme derlemesi otomasyonuna ait, burada salt okunur; \
                 {SHADOW_PREFIX}* adlı uygulamalar buradan değiştirilmez"
            ),
        );
    }
    if !allowed {
        return refuse(
            StatusCode::FORBIDDEN,
            format!("bu oturumun anahtarında {} yetkisi yok", needed.name()),
        );
    }
    match confirm {
        Confirm::Typed(typed) if typed.trim() != id => refuse(
            StatusCode::BAD_REQUEST,
            format!("onay eksik: devam etmek için uygulama kimliğini ({id}) aynen yaz"),
        ),
        _ => Ok(()),
    }
}

/// Text of the green line after a successful redirect; unknown codes show nothing.
pub fn notice(code: &str) -> Option<&'static str> {
    Some(match code {
        "moved" => "Projesi kaydedildi.",
        "tags" => "Etiketler kaydedildi.",
        "cloned" => "Kopya oluşturuldu. Durmuş halde; hazır olunca yayınla.",
        "cloned_deploy" => "Kopya oluşturuldu ve yayın sıraya alındı.",
        "created" => "Uygulama oluşturuldu. Çalışması için yayınla.",
        "database_created" => "Veritabanı oluşturuldu. Çalışması için yayınla.",
        "database_linked" => {
            "Veritabanı bağlandı. Değişken, uygulamanın bir sonraki yayınında veya yeniden başlatmasında eklenir."
        }
        "database_unlinked" => {
            "Bağlantı kaldırıldı. Değişken, bir sonraki yayında veya yeniden başlatmada kalkar."
        }
        "service_created" => "Servis oluşturuldu. Dosya gerekiyorsa ekle, sonra yayınla.",
        "template_installed" => {
            "Servis kuruldu ve yayın sıraya alındı. Aşağıdaki \"Kurulumdan sonra\" notlarını oku."
        }
        "service_saved" | "file_saved" => "Kaydedildi. Bir sonraki yayında geçerli olur.",
        "file_removed" => "Dosya silindi. Bir sonraki yayında geçerli olur.",
        "edited" => "Kaydedildi. Bir sonraki yayında veya yeniden başlatmada geçerli olur.",
        "unchanged" => "Değişen bir şey yok.",
        "deploy" => "Yayın sıraya alındı.",
        "restart" => "Yeniden başlatma sıraya alındı.",
        "stop" => "Durduruldu.",
        "start" => "Başlatıldı.",
        "rollback" => "Eski sürüme dönüş sıraya alındı.",
        "cancel" => "Yayın iptal edildi.",
        "env_set" => {
            "Değişken kaydedildi. Bir sonraki yayında veya yeniden başlatmada geçerli olur."
        }
        "env_bulk" => {
            "Değişkenler kaydedildi. Bir sonraki yayında veya yeniden başlatmada geçerli olur."
        }
        "env_removed" => {
            "Değişken silindi. Bir sonraki yayında veya yeniden başlatmada geçerli olur."
        }
        "token_revoked" => "Anahtar iptal edildi.",
        "task_saved" => "Görev kaydedildi.",
        "task_enabled" => "Görev açıldı.",
        "task_disabled" => "Görev kapatıldı.",
        "task_removed" => "Görev silindi. Şu an çalışan varsa durmaz.",
        "task_run" => "Görev sıraya alındı. Sonuç aşağıda kendiliğinden görünür.",
        "git_key" => "Anahtar oluşturuldu. Şimdi aşağıdaki anahtarı depoya ekle.",
        "git_key_removed" => {
            "Anahtar silindi. Depo ayarlarındaki açık yarısını da kaldırabilirsin."
        }
        "git_token" => "Erişim anahtarı kaydedildi. Bağlantıyı deneyebilirsin.",
        "git_token_removed" => "Erişim anahtarı silindi.",
        "git_host" => "Sunucu onaylandı. Bağlantıyı deneyebilirsin.",
        "git_push_on" => "Otomatik yayın açıldı. Depodaki webhook aynı gizli anahtarla çalışır.",
        "git_push_off" => "Otomatik yayın kapatıldı. Gönderilen kodu elle yayınlaman gerekir.",
        "git_resumed" => "Otomatik yayın devam ediyor. Bir sonraki gönderim yayınlanır.",
        "git_paths" => "İzlenen yollar kaydedildi.",
        "git_previews_on" => "PR önizlemeleri açıldı. Açılan her PR kendi adresini alacak.",
        "git_previews_off" => "PR önizlemeleri kapatıldı, açık olanlar silindi.",
        "git_preview_removed" => "Önizleme silindi.",
        "git_preview_env" => "Kaydedildi. Bir önizlemenin sonraki gönderiminde geçerli olur.",
        "git_preview_env_removed" => "Silindi. Bir önizlemenin sonraki gönderiminde geçerli olur.",
        "part_start" => "Parça başlatıldı.",
        "part_stop" => "Parça durduruldu.",
        "part_restart" => "Parça yeniden başlatıldı.",
        "registry_saved" => "Giriş kaydedildi. Dene düğmesiyle kontrol et.",
        "registry_removed" => "Giriş silindi.",
        "undeleted" => "Geri alındı. Durum birkaç saniye içinde güncellenir.",
        "trash_purged" => "Kayıt kalıcı olarak silindi. Diskteki veriler duruyor.",
        "registry_works" => "Giriş çalışıyor.",
        "backup_run" => "Yedek sıraya alındı. Sonuç aşağıda kendiliğinden görünür.",
        "backup_scheduled" => "Otomatik yedek kaydedildi.",
        "backup_unscheduled" => "Otomatik yedek kaldırıldı. Alınmış yedekler duruyor.",
        "backup_restored" => "Geri yükleme sıraya alındı. Sonuç bu sayfada görünür.",
        "backup_deleted" => "Yedek silindi.",
        "backup_copying" => "Yedek uzağa kopyalanmak üzere sıraya alındı.",
        "backup_fetching" => {
            "Yedeğin dosyası bu sunucuda yok, kovadan getiriliyor. Bitince İndir düğmesine yeniden bas."
        }
        "backup_copy_deleted" => "Uzaktaki kopya siliniyor.",
        "target_saved" => "Yedek hedefi kaydedildi. Şimdi “Bağlantıyı dene” düğmesine bas.",
        "target_works" => "Bağlantı çalışıyor: deneme dosyası yazıldı, okundu ve silindi.",
        "target_removed" => "Yedek hedefi kaldırıldı. Kovadaki kopyalar duruyor.",
        "backup_uploaded" => {
            "Dosya alındı, geri yükleme sıraya girdi. Sonuç aşağıda kendiliğinden görünür."
        }
        "database_rotate" => {
            "Parola değiştiriliyor. Sonra sayfayı yenile: yeniden başlatılması gereken uygulamalar burada çıkar."
        }
        "database_vpn_on" => "VPN erişimi açılıyor. Veritabanı yeniden oluşturuluyor.",
        "database_vpn_off" => "VPN erişimi kapatılıyor. Veritabanı yeniden oluşturuluyor.",
        "backup_moved" => "Bağlantı taşındı. Uygulamayı yeniden başlatınca geçerli olur.",
        "maintenance_on" => {
            "Bakım modu açıldı. Ziyaretçiler birkaç saniye içinde bakım sayfasını görür."
        }
        "maintenance_off" => "Bakım modu kapatıldı. Site birkaç saniye içinde yeniden açılır.",
        "rule_saved" => "Kural kaydedildi. Birkaç saniye içinde geçerli olur.",
        "rule_removed" => "Kural silindi.",
        "rechecked" => "Alan adları yeniden kontrol edildi.",
        "channel_added" => "Kanal eklendi. Deneme gönder ile dene.",
        "env_locked" => "Değişken kilitlendi. Değeri bir daha gösterilmeyecek.",
        "muted" => "Bu uygulama için bildirimler kapatıldı.",
        "unmuted" => "Bu uygulama için bildirimler açıldı.",
        "channel_saved" => "Kanal kaydedildi.",
        "channel_removed" => "Kanal silindi.",
        "channel_tested" => "Deneme bildirimi gönderildi.",
        "set_added" => "Küme oluşturuldu.",
        "set_removed" => "Küme silindi.",
        "set_var_saved" | "set_var_removed" => {
            "Kaydedildi. Bağlı uygulamalarda bir sonraki yayında veya yeniden başlatmada geçerli olur."
        }
        "attached" | "detached" => {
            "Kaydedildi. Bir sonraki yayında veya yeniden başlatmada geçerli olur."
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scopes_match_the_v1_endpoints() {
        use crate::access::required_scope;
        use axum::http::Method;
        for action in
            [Action::Deploy, Action::Restart, Action::Stop, Action::Start, Action::Rollback]
        {
            let path = format!("/v1/workloads/a/{}", action.name());
            assert_eq!(action.scope(), required_scope(&Method::POST, &path), "{action:?}");
        }
        let cancel = "/v1/workloads/a/releases/1/cancel";
        assert_eq!(Action::Cancel.scope(), required_scope(&Method::POST, cancel));
        assert_eq!(Action::Delete.scope(), required_scope(&Method::DELETE, "/v1/workloads/a"));
        assert_eq!(Action::parse("rollback"), Some(Action::Rollback));
        assert_eq!(Action::parse("shadow-builds"), None);
    }

    #[test]
    fn only_removing_actions_are_destructive() {
        assert!(Action::Stop.destructive() && Action::Delete.destructive());
        assert!(Action::Rollback.destructive());
        assert!(!Action::Deploy.destructive() && !Action::Restart.destructive());
        assert!(!Action::Start.destructive() && !Action::Cancel.destructive());
    }

    #[test]
    fn automation_scope_and_confirmation_are_checked_in_that_order() {
        let ok = |id, allowed, confirm| check(id, allowed, Scope::Write, confirm);
        // Even an admin (allowed) cannot touch shadow-*.
        let shadow = ok("shadow-1", true, Confirm::NotNeeded).unwrap_err();
        assert_eq!(shadow.status, StatusCode::FORBIDDEN);
        assert!(shadow.why.contains("deneme derlemesi otomasyonu"));
        assert_eq!(ok("app", false, Confirm::NotNeeded).unwrap_err().status, StatusCode::FORBIDDEN);
        assert_eq!(ok("app", true, Confirm::NotNeeded), Ok(()));
        assert_eq!(ok("app", true, Confirm::Typed("app")), Ok(()));
        assert_eq!(ok("app", true, Confirm::Typed(" app ")), Ok(()));
        for typed in ["", "ap", "app2", "APP", "yes"] {
            let refusal = ok("app", true, Confirm::Typed(typed)).unwrap_err();
            assert_eq!(refusal.status, StatusCode::BAD_REQUEST, "{typed:?}");
        }
        // A missing scope is reported before a missing confirmation.
        assert_eq!(ok("app", false, Confirm::Typed("")).unwrap_err().status, StatusCode::FORBIDDEN);
    }

    #[test]
    fn only_known_notices_have_text() {
        assert!(notice("deploy").is_some() && notice("<script>").is_none());
    }
}
