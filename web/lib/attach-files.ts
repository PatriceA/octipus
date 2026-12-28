/** What the server takes per message (`POST /sessions/:id/attachments`). */
export const MAX_FILES = 10;
const MAX_FILE_BYTES = 10 * 1024 * 1024;

/** The files the server would take of `files`, with room for `room` more, and why the others were left out. */
export function admitFiles(files: File[], room: number): { admitted: File[]; refused: string | null } {
  const reasons: string[] = [];
  const sound = files.filter((file) => {
    if (file.size === 0) reasons.push(`${file.name} is empty.`);
    else if (file.size > MAX_FILE_BYTES) reasons.push(`${file.name} is larger than 10 MB.`);
    else return true;
    return false;
  });
  if (sound.length > room) reasons.push(`A message takes at most ${MAX_FILES} files.`);
  return { admitted: sound.slice(0, Math.max(0, room)), refused: reasons.length ? reasons.join(' ') : null };
}
