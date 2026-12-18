import type { AutoMode } from '@/api/types';

const AUTO_MODE_LABEL: Record<AutoMode, string> = {
  body_shape: 'refused for its body shape',
  server: 'asked for a server-side check',
  stripped: 'carried the safeguards member, which a release up to 0.4.1 dropped',
};

/** The Request shape row's text. */
export function autoModeLabel(mode: AutoMode | null): string {
  return mode === null ? 'not requested' : AUTO_MODE_LABEL[mode];
}
