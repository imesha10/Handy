import React from "react";
import { useTranslation } from "react-i18next";
import { commands, type PairingStatus, type Result } from "@/bindings";
import { notify } from "@/stores/noticeStore";
import { usePhoneMicStore } from "@/stores/phoneMicStore";
import { Alert } from "../ui/Alert";
import { Button } from "../ui/Button";
import { Dialog } from "../ui/Dialog";
import { SettingContainer } from "../ui/SettingContainer";
import { Spinner } from "../ui/Spinner";

interface PhoneMicProps {
  descriptionMode?: "inline" | "tooltip";
  grouped?: boolean;
}

/** Pairs the phone that Remote Phone Mic records from, and shows its state. */
export const PhoneMic: React.FC<PhoneMicProps> = ({
  descriptionMode = "tooltip",
  grouped = false,
}) => {
  const { t } = useTranslation();
  const status = usePhoneMicStore((state) => state.status);
  if (!status) return null;

  const run = async (command: Promise<Result<null, string>>) => {
    const result = await command;
    if (result.status === "error") {
      notify({ title: t("phoneMic.failedTitle"), detail: result.error });
    }
  };
  const pair = () => run(commands.startPhonePairing());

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
            onClick={pair}
          >
            {t("phoneMic.pair")}
          </Button>
          {status.phone_name && (
            <Button
              variant="danger-ghost"
              className="shrink-0 whitespace-nowrap"
              onClick={() => run(commands.unpairPhone())}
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
      <PairingDialog
        pairing={status.pairing}
        onCancel={() => run(commands.cancelPhonePairing())}
        onConfirm={() => run(commands.confirmPhonePairing())}
        onRetry={pair}
      />
    </>
  );
};

interface PairingDialogProps {
  pairing: PairingStatus;
  onCancel: () => void;
  onConfirm: () => void;
  onRetry: () => void;
}

const PairingDialog: React.FC<PairingDialogProps> = ({
  pairing,
  onCancel,
  onConfirm,
  onRetry,
}) => {
  const { t } = useTranslation();
  const comparing = pairing.state === "comparing";
  const failed = pairing.state === "failed";

  return (
    <Dialog
      open={pairing.state !== "idle"}
      title={t("phoneMic.dialog.title")}
      closeLabel={t("common.close")}
      closeOnBackdrop={false}
      onOpenChange={(open) => !open && onCancel()}
      contentFades={false}
      footer={
        <>
          <Button variant="secondary" onClick={onCancel}>
            {failed ? t("common.close") : t("phoneMic.dialog.cancel")}
          </Button>
          {comparing && (
            <Button onClick={onConfirm} disabled={pairing.confirmed}>
              {t("phoneMic.dialog.match")}
            </Button>
          )}
          {failed && (
            <Button onClick={onRetry}>{t("phoneMic.dialog.tryAgain")}</Button>
          )}
        </>
      }
    >
      <div className="flex flex-col gap-3 text-sm" aria-live="polite">
        {pairing.state === "waiting" && (
          <>
            <div className="flex items-center gap-3">
              <Spinner />
              <p>{t("phoneMic.dialog.waiting")}</p>
            </div>
            <p className="text-ink-3">{t("phoneMic.dialog.waitingHint")}</p>
          </>
        )}
        {comparing && (
          <>
            <p>{t("phoneMic.dialog.compare", { phone: pairing.phone_name })}</p>
            <p
              dir="ltr"
              className="py-2 text-center text-4xl font-semibold tabular-nums tracking-widest"
            >
              {pairing.code.replace(/(\d{3})(?=\d)/, "$1 ")}
            </p>
            <p className="text-ink-3">
              {pairing.confirmed
                ? t("phoneMic.dialog.confirmed")
                : t("phoneMic.dialog.compareHint")}
            </p>
          </>
        )}
        {failed && <p>{t(`phoneMic.failure.${pairing.reason}`)}</p>}
      </div>
    </Dialog>
  );
};
