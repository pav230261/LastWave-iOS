/**
 * True when running as the iPhone/iPad (or other phone) build, or when the page is opened
 * with `?mobile=1` for testing the phone layout in a desktop browser.
 */
export const isMobileShell: boolean = (() => {
  if (typeof navigator === 'undefined') return false;
  try {
    if (new URLSearchParams(location.search).get('mobile') === '1') return true;
  } catch {
    // ignore
  }
  const ua = navigator.userAgent || '';
  if (/iPhone|iPod|Android/i.test(ua)) return true;
  // iPadOS reports a Mac user agent; tell it apart by touch support.
  return /iPad/.test(ua) || (/Macintosh/.test(ua) && navigator.maxTouchPoints > 1);
})();
