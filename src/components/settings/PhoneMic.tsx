import React from "react";
import { useTranslation } from "react-i18next";
import { commands } from "@/bindings";
import { runPhoneCommand, usePhoneMicStore } from "@/stores/phoneMicStore";
import { Alert } from "../ui/Alert";
import { Button } from "../ui/Button";
import { SettingContainer } from "../ui/SettingContainer";

interface PhoneMicProps {
  descriptionMode?: "inline" | "tooltip";
  grouped?: boolean;
}

/**
 * Pairs the phone that Remote Phone Mic records from, and shows its state. The
 * rest of the pairing is in `PhonePairingDialog`.
 */
export const PhoneMic: React.FC<PhoneMicProps> = ({
  descriptionMode = "tooltip",
  grouped = false,
}) => {
  const { t } = useTranslation();
  const status = usePhoneMicStore((state) => state.status);
  if (!status) return null;

  const connection =
    status.connected_via === "usb"
      ? t("phoneMic.connectedUsb")
      : status.connected_via === "wifi"
        ? t("phoneMic.connectedWifi")
        : t("phoneMic.notConnected");

  return (
    <>
      <SettingContainer
        title={t("phoneMic.title")}
        description={t("phoneMic.description")}
        descriptionMode={descriptionMode}
        grouped={grouped}
        grow
      >
        <div className="flex min-w-0 items-center gap-2">
          {status.phone_name && (
            <div className="min-w-0 text-end">
              <p className="truncate text-sm">{status.phone_name}</p>
              <p className="text-xs text-ink-3">{connection}</p>
            </div>
          )}
          <Button
            variant="secondary"
            className="shrink-0 whitespace-nowrap"
            onClick={() => runPhoneCommand(commands.startPhonePairing())}
          >
            {t("phoneMic.pair")}
          </Button>
          {status.phone_name && (
            <Button
              variant="danger-ghost"
              className="shrink-0 whitespace-nowrap"
              onClick={() => runPhoneCommand(commands.unpairPhone())}
            >
              {t("phoneMic.unpair")}
            </Button>
          )}
        </div>
      </SettingContainer>
      {status.outdated_app && (
        <Alert variant="warning" contained>
          {t(`phoneMic.outdated.${status.outdated_app}`)}
        </Alert>
      )}
      {status.pair_request !== null && (
        <Alert variant="info" contained>
          {t("phoneMic.pairRequest.detail", { phone: status.pair_request })}
        </Alert>
      )}
      {status.phone_unreachable && (
        <Alert variant="warning" contained>
          {t("phoneMic.unreachable.detail")}
        </Alert>
      )}
    </>
  );
};
