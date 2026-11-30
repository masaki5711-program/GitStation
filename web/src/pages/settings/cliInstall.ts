// The one-line installer of each gstn target (ADR-0042): the command a
// person pastes into a terminal and its label. One table, so a target the
// server ships but this build does not know shows no command.
type Translate = (key: string) => string;

const INSTALLERS: Record<string, { script: (origin: string) => string; label: (t: Translate) => string }> = {
  'windows-x86_64': {
    script: (origin) => `irm ${origin}/-/gstn/install.ps1 | iex`,
    label: (t) => t('cli.installWindows'),
  },
  'linux-x86_64': {
    script: (origin) => `curl -fsSL ${origin}/-/gstn/install.sh | sh`,
    label: (t) => t('cli.installLinux'),
  },
};

function installer(target: string) {
  return Object.hasOwn(INSTALLERS, target) ? INSTALLERS[target] : undefined;
}

/** The one-line install command of a target, or `null` when it has none. */
export function installCommand(target: string, origin: string): string | null {
  return installer(target)?.script(origin) ?? null;
}

/** The label of a target's command, or `null` when it has none. */
export function installLabel(target: string, t: Translate): string | null {
  return installer(target)?.label(t) ?? null;
}
