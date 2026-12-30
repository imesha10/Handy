import { create } from "zustand";
import { commands, events, type PhoneMicStatus } from "@/bindings";
import i18n from "@/i18n";
import { notify, useNoticeStore } from "./noticeStore";

const OUTDATED_NOTICE = "phone-mic-outdated";

interface PhoneMicStore {
  status: PhoneMicStatus | null;
  initialized: boolean;
  initialize: () => Promise<void>;
}

/** Mirrors what the backend knows about the paired phone. */
export const usePhoneMicStore = create<PhoneMicStore>()((set, get) => {
  const update = (status: PhoneMicStatus) => {
    const before = get().status?.outdated_app ?? null;
    set({ status });
    if (status.outdated_app === before) return;
    // The settings row says it too, but the user may be on another page.
    if (status.outdated_app) {
      notify({
        key: OUTDATED_NOTICE,
        title: i18n.t(`phoneMic.outdated.${status.outdated_app}Title`),
        detail: i18n.t(`phoneMic.outdated.${status.outdated_app}`),
      });
    } else {
      useNoticeStore.getState().clearLocal(OUTDATED_NOTICE);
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
