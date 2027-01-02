type Locale = "en" | "ko" | "de" | "fr" | "zh" | "zh-TW" | "ru" | "ja" | "tr" | "vi" | "pt" | "es";
const locales: readonly Locale[] = ["en", "ko", "de", "fr", "zh", "zh-TW", "ru", "ja", "tr", "vi", "pt", "es"];
type Row = readonly [string, string, string, string, string, string, string, string, string, string, string, string];

const rows = {
  "quota.remainingPercent": [
    "{pct}% left",
    "{pct}% 남음",
    "{pct} % übrig",
    "{pct} % restants",
    "剩余 {pct}%",
    "剩餘 {pct}%",
    "Осталось {pct}%",
    "残り {pct}%",
    "%{pct} kaldı",
    "Còn {pct}%",
    "{pct}% restante",
    "{pct}% restante",
  ],
  "quota.moreLimits": [
    "More limits ({count})",
    "추가 한도 ({count})",
    "Weitere Limits ({count})",
    "Autres limites ({count})",
    "更多限额 ({count})",
    "更多限額 ({count})",
    "Другие лимиты ({count})",
    "その他の上限 ({count})",
    "Diğer limitler ({count})",
    "Thêm giới hạn ({count})",
    "Mais limites ({count})",
    "Más límites ({count})",
  ],
  "quota.hideMoreLimits": [
    "Hide extra limits",
    "추가 한도 접기",
    "Zusätzliche Limits ausblenden",
    "Masquer les limites supplémentaires",
    "收起更多限额",
    "收起更多限額",
    "Скрыть дополнительные лимиты",
    "その他の上限を閉じる",
    "Ek limitleri gizle",
    "Ẩn giới hạn bổ sung",
    "Ocultar limites extras",
    "Ocultar límites adicionales",
  ],
  "accountPool.settings": [
    "Account settings",
    "계정 설정",
    "Kontoeinstellungen",
    "Paramètres du compte",
    "账号设置",
    "帳號設定",
    "Настройки аккаунта",
    "アカウント設定",
    "Hesap ayarları",
    "Cài đặt tài khoản",
    "Configurações da conta",
    "Configuración de la cuenta",
  ],
  "accountPool.hideSettings": [
    "Hide account settings",
    "계정 설정 접기",
    "Kontoeinstellungen ausblenden",
    "Masquer les paramètres du compte",
    "收起账号设置",
    "收起帳號設定",
    "Скрыть настройки аккаунта",
    "アカウント設定を閉じる",
    "Hesap ayarlarını gizle",
    "Ẩn cài đặt tài khoản",
    "Ocultar configurações da conta",
    "Ocultar configuración de la cuenta",
  ],
  "accountPool.settingsCustomized": [
    "Customized",
    "사용자 지정",
    "Angepasst",
    "Personnalisé",
    "已自定义",
    "已自訂",
    "Изменено",
    "カスタム設定あり",
    "Özelleştirildi",
    "Đã tùy chỉnh",
    "Personalizado",
    "Personalizado",
  ],
} satisfies Record<string, Row>;

export type QuotaDisplayKey = keyof typeof rows;

export function quotaDisplayCopy(locale: Locale): Record<QuotaDisplayKey, string> {
  const index = locales.indexOf(locale);
  return Object.fromEntries(
    Object.entries(rows).map(([key, row]) => [key, row[index >= 0 ? index : 0]!]),
  ) as Record<QuotaDisplayKey, string>;
}
