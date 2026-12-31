import React from "react";
import { useTranslation } from "react-i18next";
import { commands } from "@/bindings";
import { runPhoneCommand, usePhoneMicStore } from "@/stores/phoneMicStore";
import { Button } from "./ui/Button";
import { Dialog } from "./ui/Dialog";
import { Spinner } from "./ui/Spinner";

/**
 * Pairing a phone, from waiting for it to comparing the codes. Opens on any
 * page, because a notice can start it too.
 */
export const PhonePairingDialog: React.FC = () => {
  const { t } = useTranslation();
  const status = usePhoneMicStore((state) => state.status);
  if (!status) return null;

  const { pairing } = status;
  const comparing = pairing.state === "comparing";
  const failed = pairing.state === "failed";
  const cancel = () => runPhoneCommand(commands.cancelPhonePairing());

  return (
    <Dialog
      open={pairing.state !== "idle"}
      title={t("phoneMic.dialog.title")}
      closeLabel={t("common.close")}
      closeOnBackdrop={false}
      onOpenChange={(open) => !open && cancel()}
      contentFades={false}
      footer={
        <>
          <Button variant="secondary" onClick={cancel}>
            {failed ? t("common.close") : t("phoneMic.dialog.cancel")}
          </Button>
          {comparing && (
            <Button
              onClick={() => runPhoneCommand(commands.confirmPhonePairing())}
              disabled={pairing.confirmed}
            >
              {t("phoneMic.dialog.match")}
            </Button>
          )}
          {failed && (
            <Button
              onClick={() => runPhoneCommand(commands.startPhonePairing())}
            >
              {t("phoneMic.dialog.tryAgain")}
            </Button>
          )}
        </>
      }
    >
      <div className="flex flex-col gap-3 text-sm" aria-live="polite">
        {pairing.state === "waiting" && (
          <>
            <div className="flex items-center gap-3">
              <Spinner />
              <p>
                {status.phone_unreachable
                  ? t("phoneMic.unreachable.title")
                  : t("phoneMic.dialog.waiting")}
              </p>
            </div>
            <p className="text-ink-3">
              {status.phone_unreachable
                ? t("phoneMic.unreachable.detail")
                : t("phoneMic.dialog.waitingHint")}
            </p>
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
