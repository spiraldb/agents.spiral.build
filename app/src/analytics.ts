import { matchPath } from "react-router-dom";

const domain = "agents.spiral.build";
const origin = `https://${domain}`;
let lastPath: string | undefined;

/** Count path changes, including router replacements, without tracking filter changes. */
export async function trackPageview(pathname: string) {
  if (!import.meta.env.PROD || location.origin !== origin) return;

  try {
    const { init, track } = await import("@plausible-analytics/tracker");
    if (lastPath === pathname) return;
    if (lastPath === undefined) {
      init({
        domain,
        autoCapturePageviews: false,
        logging: false,
        // Discard the SDK's default referrer, URL and any event properties.
        transformRequest({ n, d, u, v }) {
          if (n !== "pageview") return null;
          const page = pagePath(new URL(u).pathname);
          return page ? { n, d, v, u: origin + page } : null;
        },
      });
    }
    lastPath = pathname;
    track("pageview", { url: origin + pathname });
  } catch {
    // Blocking analytics must not interrupt navigation.
  }
}

const pages = ["/sessions", "/usage", "/exposure", "/datasets", "/setup", "/admin"];

/** Project and session identifiers never become part of an analytics URL. */
export function pagePath(pathname: string) {
  if (pathname === "/") return "/";
  if (matchPath("/projects/:project/sessions/:id", pathname)) return "/sessions/detail";
  return pages.find((page) => matchPath(`/projects/:project${page}`, pathname));
}
