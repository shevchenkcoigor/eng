// Injected into every frame by Tauri (initialization_script_for_all_frames) and embedded with
// include_str!. It is plain JavaScript on purpose: injected page scripts have no TypeScript build.
// It reads the captions the YouTube player shows and posts them to the parent window.
// No Tauri IPC and no network calls here.
(() => {
  const SOURCE = "eng-yt-captions";
  const CAPTION_SELECTOR = ".ytp-caption-segment";
  const HOSTS = ["www.youtube.com", "www.youtube-nocookie.com"];

  if (window === window.top) return;
  if (!HOSTS.includes(location.hostname)) return;
  if (!location.pathname.startsWith("/embed/")) return;

  const post = (message) => window.parent.postMessage({ source: SOURCE, ...message }, "*");

  const captionText = () =>
    Array.from(document.querySelectorAll(CAPTION_SELECTOR))
      .map((segment) => segment.textContent.trim())
      .filter((text) => text !== "")
      .join(" ");

  let last = "";
  const check = () => {
    const text = captionText();
    if (text === last) return;
    last = text;
    const video = document.querySelector("video");
    post({ text, time: video ? video.currentTime : null });
  };

  post({ ready: true });
  new MutationObserver(check).observe(document.documentElement, {
    childList: true,
    subtree: true,
    characterData: true,
  });
})();
