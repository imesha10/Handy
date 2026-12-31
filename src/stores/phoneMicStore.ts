import { create } from "zustand";
import { commands, events, type PhoneMicStatus, type Result } from "@/bindings";
import i18n from "@/i18n";
import { notify, useNoticeStore, type NotifyOptions } from "./noticeStore";

/** Runs a command for the phone, and says so if it fails. */
export const runPhoneCommand = async (
  command: Promise<Result<null, string>>,
) => {
  const result = await command;
  if (result.status === "error") {
    notify({ title: i18n.t("phoneMic.failedTitle"), detail: result.error });
  }
};

/**
 * What the user has to know even on another page. The settings row says it too.
 * Each one ends when the backend says that it's over.
 */
const NOTICES: Record<
  string,
  (status: PhoneMicStatus) => NotifyOptions | null
> = {
  "phone-mic-outdated": ({ outdated_app }) =>
    outdated_app && {
      title: i18n.t(`phoneMic.outdated.${outdated_app}Title`),
      detail: i18n.t(`phoneMic.outdated.${outdated_app}`),
    },
  "phone-mic-pair-request": ({ pair_request, pairing }) =>
    pair_request !== null && pairing.state === "idle"
      ? {
          level: "warning",
          title: i18n.t("phoneMic.pairRequest.title"),
          detail: i18n.t("phoneMic.pairRequest.detail", {
            phone: pair_request,
          }),
          action: {
            label: i18n.t("phoneMic.pair"),
            onClick: () => runPhoneCommand(commands.startPhonePairing()),
          },
        }
      : null,
  // The pairing dialog says it itself.
  "phone-mic-unreachable": ({ phone_unreachable, pairing }) =>
    phone_unreachable && pairing.state === "idle"
      ? {
          level: "warning",
          title: i18n.t("phoneMic.unreachable.title"),
          detail: i18n.t("phoneMic.unreachable.detail"),
        }
      : null,
};

interface PhoneMicStore {
  status: PhoneMicStatus | null;
  initialized: boolean;
  initialize: () => Promise<void>;
}

/** Mirrors what the backend knows about the paired phone. */
export const usePhoneMicStore = create<PhoneMicStore>()((set, get) => {
  const update = (status: PhoneMicStatus) => {
    const before = get().status;
    set({ status });
    for (const [key, noticeFor] of Object.entries(NOTICES)) {
      const notice = noticeFor(status);
      const old = before && noticeFor(before);
      if (notice?.title === old?.title && notice?.detail === old?.detail) {
        continue;
      }
      if (notice) notify({ key, ...notice });
      else useNoticeStore.getState().clearLocal(key);
    }
  };

  return {
    status: null,
    initialized: false,

    initialize: async () => {
      if (get().initialized) return;
      set({ initialized: true });

      // Listen first so nothing is missed. An event then outranks the
      // snapshot, which may have been read before it.
      await events.phoneMicStatusChanged.listen(({ payload }) =>
        update(payload.status),
      );
      const status = await commands.getPhoneMicStatus();
      if (!get().status) update(status);
    },
  };
});
