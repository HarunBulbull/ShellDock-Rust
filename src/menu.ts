const MARGIN = 6;

/**
 * Ref callback for `.context-menu` elements. React positions the menu at the
 * click point; this moves it back inside the window, opening upwards or to
 * the left when there is no room below or to the right.
 *
 * Use as `ref={(el) => clampMenu(el)}` so it runs after every render.
 */
export function clampMenu(element: HTMLElement | null) {
  if (!element) return;
  const rect = element.getBoundingClientRect();
  const width = window.innerWidth;
  const height = window.innerHeight;
  let left = rect.left;
  let top = rect.top;
  if (left + rect.width > width - MARGIN)
    left = Math.max(
      MARGIN,
      Math.min(left - rect.width, width - rect.width - MARGIN),
    );
  if (top + rect.height > height - MARGIN)
    top = Math.max(
      MARGIN,
      Math.min(top - rect.height, height - rect.height - MARGIN),
    );
  if (left !== rect.left) element.style.left = `${left}px`;
  if (top !== rect.top) element.style.top = `${top}px`;
}
