// Helper session ids, as `devsandbox exec --session` takes them: `<unix secs:010>-<4 hex>`
// (`commands::exec::checked_session_id`), so they sort by start time.

export const SESSION_ID = /^\d{10}-[0-9a-f]{4}$/;

export function mintSessionId(nowMs: number, random: number): string {
  const secs = String(Math.floor(nowMs / 1000)).padStart(10, '0');
  const hex = Math.floor(random * 0x10000).toString(16).padStart(4, '0');
  return `${secs}-${hex}`;
}
