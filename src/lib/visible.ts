// Whether an element can be seen, so what is out of sight does not load
// images nor keep timers. The list scrolls inside ".content-scroll", not in
// the page, so that is what "near the edge" is measured against.

const scroller = (node: Element) => node.closest(".content-scroll");

/** Says each time the element comes into view or leaves it; a hidden or minimized window counts as out of view. */
export function onScreen(node: Element, change: (visible: boolean) => void) {
  let inView = false;
  let last = false;
  const tell = () => {
    const visible = inView && !document.hidden;
    if (visible !== last) change((last = visible));
  };
  const observer = new IntersectionObserver((entries) => {
    inView = entries[entries.length - 1].isIntersecting;
    tell();
  });
  observer.observe(node);
  document.addEventListener("visibilitychange", tell);
  return {
    destroy() {
      observer.disconnect();
      document.removeEventListener("visibilitychange", tell);
    },
  };
}

/** Calls once, when the element is in view or about to be. */
export function whenNear(node: Element, near: () => void) {
  const observer = new IntersectionObserver(
    (entries) => {
      if (!entries.some((entry) => entry.isIntersecting)) return;
      observer.disconnect();
      near();
    },
    { root: scroller(node), rootMargin: "400px 0px" },
  );
  observer.observe(node);
  return { destroy: () => observer.disconnect() };
}
