import { IconClose } from "../icons";

type Props = {
  onDismiss: () => void;
};

/** One-time note after an upgrade switched "start with Windows" on. */
export function StartupNotice({ onDismiss }: Props) {
  return (
    <div className="notice-band" role="status">
      <span className="min-w-0 flex-1">
        <b style={{ color: "var(--text)" }}>
          Cliptrace now opens when you sign in to Windows.
        </b>
        {" You can turn this off in Settings."}
      </span>
      <button
        type="button"
        className="btn-ico !h-6 !w-6"
        aria-label="Dismiss"
        onClick={onDismiss}
      >
        <IconClose className="h-3.5 w-3.5" />
      </button>
    </div>
  );
}
