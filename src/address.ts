// Keep invalid YouTube URLs in the dialog instead of sending them to the
// torrent importer. The native command validates and canonicalizes again.
export function addressKind(address: string): "torrent" | "video" | "invalid-video" {
  let url: URL;
  try {
    url = new URL(address.trim());
  } catch {
    return "torrent";
  }
  const short = url.hostname === "youtu.be";
  if (!short && !["youtube.com", "www.youtube.com", "m.youtube.com"].includes(url.hostname)) {
    return "torrent";
  }
  if (url.protocol !== "https:" || url.username || url.password || url.port) {
    return "invalid-video";
  }
  const id = short
    ? url.pathname.slice(1)
    : url.pathname === "/watch"
      ? url.searchParams.get("v")
      : url.pathname.match(/^\/shorts\/(.+)$/)?.[1];
  return id && /^[a-zA-Z0-9_-]{11}$/.test(id) ? "video" : "invalid-video";
}
