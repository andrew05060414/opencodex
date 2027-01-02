import { useId, useState } from "react";
import { DEFAULT_ACCOUNT_PRIORITY, normalizeAccountPriority } from "../../account-priority";
import { useT } from "../../i18n/translation-context";
import { IconChevron } from "../../icons";
import AccountAutoSwitchControl from "../AccountAutoSwitchControl";
import AccountPriorityControl from "../AccountPriorityControl";
import type { OAuthAccountRow, ProviderAuthHandlers } from "./types";

interface AccountPoolControlsDisclosureProps {
  providerName: string;
  account: OAuthAccountRow;
  accountLabel: string;
  accountsCount: number;
  isAnthropicPool: boolean;
  disabled: boolean;
  onAccountPriority?: ProviderAuthHandlers["onAccountPriority"];
  onAccountThreshold?: ProviderAuthHandlers["onAccountThreshold"];
}

export default function AccountPoolControlsDisclosure({
  providerName,
  account,
  accountLabel,
  accountsCount,
  isAnthropicPool,
  disabled,
  onAccountPriority,
  onAccountThreshold,
}: AccountPoolControlsDisclosureProps) {
  const t = useT();
  const [open, setOpen] = useState(false);
  const panelId = useId();
  const showPriority = isAnthropicPool && account.priority !== undefined && accountsCount > 1 && onAccountPriority;
  const showThreshold = isAnthropicPool && account.autoSwitchThresholdOverride !== undefined
    && account.autoSwitchThreshold !== undefined && onAccountThreshold;
  if (!showPriority && !showThreshold) return null;

  const isCustomized = (Boolean(showPriority) && normalizeAccountPriority(account.priority) !== DEFAULT_ACCOUNT_PRIORITY)
    || (Boolean(showThreshold) && account.autoSwitchThresholdOverride !== null);

  return (
    <div className="account-pool-controls-disclosure">
      <button
        type="button"
        className="quota-stacked-more-toggle account-pool-controls-toggle"
        aria-expanded={open}
        aria-controls={panelId}
        onClick={() => setOpen(prev => !prev)}
      >
        <IconChevron
          width={13}
          height={13}
          aria-hidden="true"
          className={`quota-disclosure-chevron${open ? " is-open" : ""}`}
        />
        <span>{open ? t("accountPool.hideSettings") : t("accountPool.settings")}</span>
        {isCustomized && (
          <span className="badge badge-muted account-pool-controls-badge">{t("accountPool.settingsCustomized")}</span>
        )}
      </button>
      {open && (
        <div id={panelId} className="account-pool-controls-panel">
          {showPriority && (
            <AccountPriorityControl
              value={account.priority!}
              selectId={`anthropic-priority-${account.id}`}
              disabled={disabled}
              onChange={value => {
                if (value !== normalizeAccountPriority(account.priority)) {
                  void onAccountPriority!(providerName, account, value);
                }
              }}
            />
          )}
          {showThreshold && (
            <AccountAutoSwitchControl
              accountLabel={accountLabel}
              inputId={`anthropic-threshold-${account.id}`}
              globalThreshold={account.autoSwitchThreshold!}
              override={account.autoSwitchThresholdOverride!}
              hintText={t("pws.anthropicAccountThresholdHint")}
              disabled={disabled}
              onChange={value => onAccountThreshold!(providerName, account, value)}
            />
          )}
        </div>
      )}
    </div>
  );
}
