// Hand bytes the API answered (a ZIP) to the browser as a download: an
// object URL on a temporary `<a download>` (no navigation, no inline
// script; CSP-safe). The URL is released once the click has been handled.
export function saveBlob(blob: Blob, name: string): void {
  const url = URL.createObjectURL(blob);
  const a = document.createElement('a');
  a.href = url;
  a.download = name;
  a.rel = 'noopener';
  document.body.append(a);
  a.click();
  a.remove();
  window.setTimeout(() => {
    URL.revokeObjectURL(url);
  }, 1000);
}
