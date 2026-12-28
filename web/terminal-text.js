(() => {
  "use strict";
  // Renders a terminal as ordinary page text. xterm.js stays the VT parser and
  // the keyboard/IME input, but is not visible: this view draws its buffer,
  // scrollback included, as one text line per row, so scrolling, long-press
  // selection handles, double-click and drag all behave like on any web page.
  // While text is selected the view is frozen; output keeps being parsed and
  // appears when the selection is cleared.
  const COPY_GAP_PX = 30;
  const AUTO_COPY_MS = 3000;
  const BOTTOM_SLACK_PX = 4;
  const ANSI = [
    "#111827", "#fb7185", "#6ee7b7", "#fbbf24", "#7dd3fc", "#c4b5fd", "#67e8f9", "#dbe4ee",
    "#64748b", "#fda4af", "#a7f3d0", "#fde68a", "#bae6fd", "#ddd6fe", "#a5f3fc", "#f8fafc",
  ];
  const FOREGROUND = "#dce5ef";
  const BACKGROUND = "#090c12";
  const MIN_CONTRAST = 4.5;
  const MODIFIER_KEYS = new Set(["Shift", "Control", "Alt", "Meta", "CapsLock", "Fn", "AltGraph"]);

  const views = new Set();

  const el = (tag, className, text) => {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined) node.textContent = text;
    return node;
  };

  // ---- colours -----------------------------------------------------------

  const hex = (value) => `#${value.toString(16).padStart(6, "0")}`;
  function paletteColor(index) {
    if (index < 16) return ANSI[index];
    if (index >= 232) {
      const level = 8 + (index - 232) * 10;
      return hex((level << 16) | (level << 8) | level);
    }
    const step = (value) => (value ? 55 + value * 40 : 0);
    const cube = index - 16;
    return hex((step(Math.floor(cube / 36)) << 16) | (step(Math.floor(cube / 6) % 6) << 8) | step(cube % 6));
  }

  const channels = (color) => [1, 3, 5].map((at) => parseInt(color.slice(at, at + 2), 16));
  function luminance(rgb) {
    const [r, g, b] = rgb.map((value) => {
      const part = value / 255;
      return part <= 0.03928 ? part / 12.92 : ((part + 0.055) / 1.055) ** 2.4;
    });
    return 0.2126 * r + 0.7152 * g + 0.0722 * b;
  }
  const contrast = (a, b) => (Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05);

  // Moves unreadable foregrounds towards white or black, like xterm's
  // minimumContrastRatio did.
  const readableCache = new Map();
  function readable(foreground, background) {
    const key = foreground + background;
    let result = readableCache.get(key);
    if (result) return result;
    result = foreground;
    const back = luminance(channels(background));
    const target = contrast(1, back) >= contrast(0, back) ? 255 : 0;
    let rgb = channels(foreground);
    for (let i = 0; i < 24 && contrast(luminance(rgb), back) < MIN_CONTRAST; i += 1) {
      rgb = rgb.map((value) => Math.round(value + (target - value) * 0.15));
      result = hex((rgb[0] << 16) | (rgb[1] << 8) | rgb[2]);
    }
    if (readableCache.size > 4096) readableCache.clear();
    readableCache.set(key, result);
    return result;
  }

  // ---- clipboard ---------------------------------------------------------

  // navigator.clipboard only exists on HTTPS and localhost. execCommand covers
  // plain-HTTP access from other hosts, but needs a user gesture.
  async function writeClipboard(text) {
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch (_) { /* fall through */ }
    let written = false;
    const onCopy = (event) => {
      event.preventDefault();
      event.stopImmediatePropagation();
      event.clipboardData.setData("text/plain", text);
      written = true;
    };
    document.addEventListener("copy", onCopy, true);
    try { document.execCommand("copy"); } catch (_) { /* unsupported */ }
    document.removeEventListener("copy", onCopy, true);
    return written;
  }

  // ---- view --------------------------------------------------------------

  function attach(session, options) {
    const { term, surface } = session;
    const host = surface.querySelector(".terminal-host");
    const screen = surface.querySelector(".xterm-screen");
    const textarea = surface.querySelector(".xterm-helper-textarea");
    const root = el("div", "terminal-text");
    // Focusable so key presses still arrive after a selection took focus.
    root.tabIndex = -1;
    const list = el("div", "terminal-lines");
    root.append(list);
    host.append(root);

    const toolbar = el("div", "terminal-copy");
    toolbar.hidden = true;
    const copyButton = el("button", "terminal-copy-button", "Copy");
    copyButton.type = "button";
    toolbar.append(copyButton);
    surface.append(toolbar);

    const lines = [];       // line elements, same index as the xterm buffer row
    let kind = "";          // buffer type the lines were drawn from
    let base = 0;           // baseY at the last draw
    let marker = null;      // follows the last scrollback row through trimming
    let stale = true;       // the whole view has to be redrawn
    let dirty = true;
    let frame = 0;
    let cellWidth = 0;
    let cellHeight = 0;
    let selecting = false;
    let pressed = false;
    let follow = true;      // stay at the newest line
    let cursorVisible = true;
    let autoCopyTimer = 0;
    let disposed = false;
    const charWidths = new Map();
    const measure = document.createElement("canvas").getContext("2d");
    const cellA = term.buffer.active.getNullCell();

    const frozen = () => selecting || pressed;

    function measureCells() {
      const rect = screen.getBoundingClientRect();
      if (!rect.width || !rect.height) return false;
      const width = rect.width / term.cols;
      const height = rect.height / term.rows;
      if (Math.abs(width - cellWidth) > 0.001 || Math.abs(height - cellHeight) > 0.001) {
        cellWidth = width;
        cellHeight = height;
        const { fontSize, fontFamily } = term.options;
        measure.font = `${fontSize}px ${fontFamily}`;
        charWidths.clear();
        root.style.fontFamily = fontFamily;
        root.style.fontSize = `${fontSize}px`;
        root.style.lineHeight = `${height}px`;
        root.style.letterSpacing = `${(width - measure.measureText("W".repeat(64)).width / 64).toFixed(4)}px`;
        root.style.setProperty("--terminal-row-height", `${height}px`);
        stale = true;
      }
      // A whole number of rows keeps the last screen on xterm's own grid,
      // which is where the browser places the input caret and IME text.
      root.style.height = `${cellHeight * term.rows}px`;
      root.classList.toggle("is-wide", cellWidth * term.cols > host.clientWidth + 1);
      return true;
    }

    // Glyphs from a fallback font can be wider or narrower than their cells.
    function offGrid(chars, width) {
      if (width === 1 && chars.length === 1 && chars.charCodeAt(0) < 0x7f) return false;
      const key = width + chars;
      let result = charWidths.get(key);
      if (result === undefined) {
        const base1 = measure.measureText("W").width;
        result = Math.abs(measure.measureText(chars).width - base1 * width) > 0.05;
        if (charWidths.size > 8192) charWidths.clear();
        charWidths.set(key, result);
      }
      return result;
    }

    function cellStyle(cell) {
      const bold = cell.isBold() !== 0;
      let fg = "";
      let bg = "";
      if (cell.isFgRGB()) fg = hex(cell.getFgColor());
      else if (cell.isFgPalette()) {
        const index = cell.getFgColor();
        fg = paletteColor(bold && index < 8 ? index + 8 : index);
      }
      if (cell.isBgRGB()) bg = hex(cell.getBgColor());
      else if (cell.isBgPalette()) bg = paletteColor(cell.getBgColor());
      if (cell.isInverse()) [fg, bg] = [bg || BACKGROUND, fg || FOREGROUND];
      if (fg || bg) fg = readable(fg || FOREGROUND, bg || BACKGROUND);
      let flags = "";
      if (bold) flags += "b";
      if (cell.isDim()) flags += "d";
      if (cell.isItalic()) flags += "i";
      if (cell.isUnderline()) flags += "u";
      if (cell.isStrikethrough()) flags += "s";
      if (cell.isOverline()) flags += "o";
      if (cell.isInvisible()) flags += "h";
      return `${fg}|${bg}|${flags}`;
    }

    // One run per stretch of equal style. Cursor and off-grid glyphs get their own.
    function readRuns(line, cursorColumn, continues) {
      const runs = [];
      let last = null;
      const width = line ? Math.min(line.length, term.cols) : 0;
      let end = 0; // columns up to the last visible cell
      for (let column = 0; column < width; column += 1) {
        const cell = line.getCell(column, cellA);
        if (!cell) break;
        const cells = cell.getWidth();
        if (!cells) continue;
        const chars = cell.getChars();
        const style = cellStyle(cell);
        const cursor = column === cursorColumn;
        const fixed = Boolean(chars) && offGrid(chars, cells);
        const text = chars || " ";
        if (last && !cursor && !last.cursor && !fixed && !last.fixed && last.style === style) last.text += text;
        else {
          last = { text, style, cursor, fixed: fixed ? cells : 0 };
          runs.push(last);
        }
        const [, bg, flags] = style.split("|");
        if ((chars && chars !== " ") || bg || cursor || /[uso]/.test(flags)) end = runs.length;
      }
      runs.length = end;
      const tail = runs[end - 1];
      if (tail && !continues && tail.style === "||" && !tail.cursor && !tail.fixed) tail.text = tail.text.replace(/ +$/, "");
      return runs;
    }

    function drawLine(node, index, buffer, cursorRow) {
      const line = buffer.getLine(index);
      // After a full-width line the cursor waits past the last column.
      const cursorColumn = index === cursorRow ? Math.min(buffer.cursorX, term.cols - 1) : -1;
      const runs = readRuns(line, cursorColumn, Boolean(buffer.getLine(index + 1)?.isWrapped));
      const key = runs.map((run) => `${run.style}${run.cursor ? "\u0001" : ""}${run.fixed || ""}\u0002${run.text}`).join("\u0003");
      node._wrapped = Boolean(line?.isWrapped);
      if (node._key === key) return;
      node._key = key;
      const parts = runs.map((run) => {
        if (run.style === "||" && !run.cursor && !run.fixed) return document.createTextNode(run.text);
        const span = el("span", "", run.text);
        const [fg, bg, flags] = run.style.split("|");
        if (fg) span.style.color = fg;
        if (bg) span.style.backgroundColor = bg;
        for (const flag of flags) span.classList.add(`t-${flag}`);
        if (run.cursor) span.classList.add("terminal-cursor");
        if (run.fixed) {
          span.classList.add("t-cell");
          span.style.width = `${cellWidth * run.fixed}px`;
        }
        return span;
      });
      // A line break element gives empty rows a caret position without text.
      if (!parts.length) parts.push(document.createElement("br"));
      node.replaceChildren(...parts);
    }

    function draw() {
      frame = 0;
      if (disposed || !dirty || frozen()) return;
      // Hidden tabs are drawn when they are opened.
      if (surface.hidden || !measureCells()) return;
      dirty = false;
      const buffer = term.buffer.active;
      const fromBottom = root.scrollHeight - root.scrollTop;
      const wasStale = stale;
      let removed = 0;
      let first = 0;
      if (!stale && buffer.type === kind && buffer.length >= lines.length) {
        if (buffer.type === "alternate") first = 0;
        else if (marker && !marker.isDisposed && marker.line >= 0) {
          removed = base - 1 - marker.line;
          first = Math.min(marker.line + 1, buffer.baseY);
          if (removed < 0) stale = true;
        } else if (base > 0 || buffer.baseY >= term.options.scrollback) stale = true;
      } else stale = true;
      if (stale) {
        removed = 0;
        first = 0;
      }
      if (removed) for (const node of lines.splice(0, removed)) node.remove();

      const cursorRow = cursorVisible ? buffer.baseY + buffer.cursorY : -1;
      const added = document.createDocumentFragment();
      for (let index = first; index < buffer.length; index += 1) {
        let node = lines[index];
        if (!node) {
          node = el("div", "terminal-line");
          lines.push(node);
          added.append(node);
        }
        drawLine(node, index, buffer, cursorRow);
      }
      while (lines.length > buffer.length) lines.pop().remove();
      list.append(added);

      stale = false;
      kind = buffer.type;
      base = buffer.baseY;
      marker?.dispose();
      marker = kind === "normal" && base > 0 ? term.registerMarker(-1 - buffer.cursorY) || null : null;

      if (follow) root.scrollTop = root.scrollHeight;
      else if (wasStale) root.scrollTop = root.scrollHeight - fromBottom;
      else if (removed) root.scrollTop -= removed * cellHeight;
    }

    function schedule() {
      dirty = true;
      if (!frame && !disposed && !frozen()) frame = requestAnimationFrame(draw);
    }

    function invalidate() {
      stale = true;
      schedule();
    }

    // ---- selection -------------------------------------------------------

    function selectionRange() {
      const selection = document.getSelection();
      if (!selection?.rangeCount || selection.isCollapsed) return null;
      const range = selection.getRangeAt(0);
      return range.intersectsNode(list) && (list.contains(selection.anchorNode) || list.contains(selection.focusNode))
        ? range : null;
    }

    // Selected text with soft-wrapped rows joined and screen padding removed.
    function selectedText() {
      const range = selectionRange();
      if (!range) return "";
      const indexOf = (container) => {
        const node = (container.nodeType === 1 ? container : container.parentElement)?.closest(".terminal-line");
        return node ? lines.indexOf(node) : -1;
      };
      let from = indexOf(range.startContainer);
      let to = indexOf(range.endContainer);
      if (from < 0) from = lines.findIndex((node) => range.intersectsNode(node));
      if (to < 0) {
        to = lines.length - 1;
        while (to > from && !range.intersectsNode(lines[to])) to -= 1;
      }
      if (from < 0) return "";
      let text = "";
      for (let index = from; index <= to; index += 1) {
        const node = lines[index];
        const part = document.createRange();
        part.selectNodeContents(node);
        if (node.contains(range.startContainer)) part.setStart(range.startContainer, range.startOffset);
        if (node.contains(range.endContainer)) part.setEnd(range.endContainer, range.endOffset);
        let value = part.toString();
        const continues = lines[index + 1]?._wrapped;
        // Only padding at the end of the row is dropped, not a selected space.
        if (!continues && node.textContent.endsWith(value)) value = value.replace(/[ \u00a0]+$/, "");
        text += value;
        if (index < to && !continues) text += "\n";
      }
      return text;
    }

    function placeToolbar() {
      const range = selecting ? selectionRange() : null;
      if (!range) {
        toolbar.hidden = true;
        return;
      }
      toolbar.hidden = false;
      const box = surface.getBoundingClientRect();
      const rect = range.getBoundingClientRect();
      const width = toolbar.offsetWidth;
      const height = toolbar.offsetHeight;
      const limit = box.height - height - 8;
      let top = rect.bottom - box.top + COPY_GAP_PX;
      if (top > limit) {
        // No room below: use the same gap above, or stay in view for a tall selection.
        const above = rect.top - box.top - COPY_GAP_PX - height;
        top = above >= 8 ? above : limit;
      }
      const middle = (rect.left + rect.right) / 2 - box.left - width / 2;
      toolbar.style.top = `${Math.max(8, top)}px`;
      toolbar.style.left = `${Math.max(8, Math.min(box.width - width - 8, middle))}px`;
    }

    function selectionChanged() {
      const active = Boolean(selectionRange());
      clearTimeout(autoCopyTimer);
      if (active) {
        const text = selectedText();
        autoCopyTimer = window.setTimeout(async () => {
          // Only the async API works without a user gesture.
          if (!navigator.clipboard || !selecting || selectedText() !== text || !text) return;
          try {
            await navigator.clipboard.writeText(text);
            options.toast("Selection copied.");
          } catch (_) { /* the Copy button still works */ }
        }, AUTO_COPY_MS);
      }
      if (active !== selecting) {
        selecting = active;
        surface.classList.toggle("is-selecting", active);
        if (!active) resume();
      }
      placeToolbar();
    }

    // Leaving the frozen state shows everything that arrived meanwhile.
    function resume() {
      if (frozen()) return;
      if (dirty) schedule();
      options.onResume();
    }

    function clearSelection() {
      if (selectionRange()) document.getSelection().removeAllRanges();
      selectionChanged();
    }

    async function copy() {
      const text = selectedText();
      if (!text) return false;
      const copied = await writeClipboard(text);
      options.toast(copied ? "Selection copied." : "Clipboard access was denied.");
      if (copied) {
        clearSelection();
        options.focus();
      }
      return copied;
    }

    // ---- pointer, wheel and touch ----------------------------------------

    const appWantsMouse = () => term.modes.mouseTrackingMode !== "none";
    const appWantsWheel = () => appWantsMouse() || term.buffer.active.type === "alternate" || options.remoteScroll();

    // xterm encodes mouse reports in whichever protocol the app asked for.
    function sendMouse(type, event, extra = {}) {
      const Kind = type === "wheel" ? WheelEvent : MouseEvent;
      screen.dispatchEvent(new Kind(type, {
        bubbles: true, cancelable: true, view: window,
        clientX: event.clientX, clientY: event.clientY, button: 0, ...extra,
      }));
    }

    const release = () => {
      if (!pressed) return;
      pressed = false;
      // Let the browser settle the selection before output resumes.
      window.setTimeout(() => { if (!disposed) { selectionChanged(); resume(); } }, 0);
    };
    let dismissing = false;
    const pointerDown = (event) => {
      if (event.button !== 0) return;
      pressed = true;
      dismissing = selecting;
    };
    const click = (event) => {
      if (event.button !== 0 || selectionRange()) return;
      // The click that clears a selection is not meant for the app, and must
      // not bring up the on-screen keyboard.
      if (dismissing) {
        if (event.pointerType !== "touch") options.focus();
        return;
      }
      if (appWantsMouse() && !event.shiftKey && follow) {
        sendMouse("mousedown", event, { buttons: 1, ctrlKey: event.ctrlKey, altKey: event.altKey });
        sendMouse("mouseup", event, { ctrlKey: event.ctrlKey, altKey: event.altKey });
      }
      options.focus();
    };
    const mouseMove = (event) => {
      if (!event.buttons && !selecting && term.modes.mouseTrackingMode === "any") sendMouse("mousemove", event);
    };
    const wheel = (event) => {
      if (event.ctrlKey || event.shiftKey || !appWantsWheel()) return; // browser zoom, or native scrolling
      event.preventDefault();
      if (!selecting) sendMouse("wheel", event, { deltaY: event.deltaY, deltaMode: event.deltaMode });
    };

    // Full-screen apps have no page to scroll: a swipe becomes wheel steps.
    let swipe = null;
    const touchStart = (event) => {
      const touch = event.touches[0];
      swipe = event.touches.length === 1 && !selecting && appWantsWheel() ? { y: touch.clientY } : null;
    };
    const touchMove = (event) => {
      if (!swipe || selecting) return;
      const touch = event.touches[0];
      if (event.cancelable) event.preventDefault();
      const step = cellHeight || 16;
      while (Math.abs(touch.clientY - swipe.y) >= step) {
        const direction = touch.clientY < swipe.y ? 1 : -1;
        swipe.y -= direction * step;
        sendMouse("wheel", touch, { deltaY: direction, deltaMode: 1 });
      }
    };

    const scrolled = () => {
      const bottom = root.scrollHeight - root.clientHeight - root.scrollTop <= BOTTOM_SLACK_PX;
      follow = bottom;
      if (selecting) placeToolbar();
      options.onScroll();
    };

    // ---- keyboard --------------------------------------------------------

    const isCopyKey = (event) => (event.ctrlKey || event.metaKey) && !event.altKey && event.key.toLowerCase() === "c";

    // Keys pressed while the text has focus belong to the terminal.
    const keyDown = (event) => {
      if (MODIFIER_KEYS.has(event.key) || event.isComposing) return;
      if (selecting && isCopyKey(event)) {
        event.preventDefault();
        copy();
        return;
      }
      const hadSelection = selecting;
      clearSelection();
      options.focus();
      if (hadSelection && event.key === "Escape") {
        event.preventDefault();
        return;
      }
      const forwarded = new KeyboardEvent("keydown", {
        key: event.key, code: event.code, location: event.location, repeat: event.repeat,
        ctrlKey: event.ctrlKey, shiftKey: event.shiftKey, altKey: event.altKey, metaKey: event.metaKey,
        bubbles: false, cancelable: true,
      });
      Object.defineProperty(forwarded, "keyCode", { value: event.keyCode });
      Object.defineProperty(forwarded, "which", { value: event.keyCode });
      // Unhandled keys continue as native text input in the focused textarea.
      if (!textarea.dispatchEvent(forwarded)) event.preventDefault();
    };
    const onCopy = (event) => {
      const text = selectedText();
      if (!text) return;
      event.preventDefault();
      event.clipboardData.setData("text/plain", text);
    };

    function scrollToBottom() {
      follow = true;
      root.scrollTop = root.scrollHeight;
      options.onScroll();
    }

    root.addEventListener("pointerdown", pointerDown);
    window.addEventListener("pointerup", release);
    window.addEventListener("pointercancel", release);
    window.addEventListener("blur", release);
    root.addEventListener("click", click);
    root.addEventListener("mousemove", mouseMove);
    root.addEventListener("wheel", wheel, { passive: false });
    root.addEventListener("touchstart", touchStart, { passive: true });
    root.addEventListener("touchmove", touchMove, { passive: false });
    root.addEventListener("scroll", scrolled, { passive: true });
    root.addEventListener("keydown", keyDown);
    root.addEventListener("copy", onCopy);
    for (const type of ["input", "paste"]) textarea.addEventListener(type, scrollToBottom);
    // Keep the selection while its button is pressed.
    toolbar.addEventListener("pointerdown", (event) => event.preventDefault());
    toolbar.addEventListener("mousedown", (event) => event.preventDefault());
    copyButton.addEventListener("click", copy);

    const setCursor = (visible) => (params) => {
      if (params.includes(25)) cursorVisible = visible;
      return false;
    };
    const subscriptions = [
      term.onWriteParsed(schedule),
      term.onResize(invalidate),
      term.buffer.onBufferChange(invalidate),
      term.parser.registerCsiHandler({ prefix: "?", final: "h" }, setCursor(true)),
      term.parser.registerCsiHandler({ prefix: "?", final: "l" }, setCursor(false)),
      term.parser.registerEscHandler({ final: "c" }, () => { cursorVisible = true; stale = true; return false; }),
    ];

    const view = {
      root,
      refresh: schedule,
      // The buffer was replaced, e.g. by a snapshot after reconnecting.
      reset() { cursorVisible = true; invalidate(); },
      isSelecting: () => frozen(),
      hasSelection: () => selecting,
      isAtBottom: () => follow,
      scrollToBottom,
      scrollPages(pages) { root.scrollTop += pages * Math.max(cellHeight, root.clientHeight - cellHeight); },
      copy,
      clearSelection,
      selectionChanged,
      placeToolbar,
      // Buffer cell under a pointer, for link and path previews.
      cellAt(event) {
        const node = event.target.closest?.(".terminal-line");
        const row = node ? lines.indexOf(node) : -1;
        if (row < 0 || !cellWidth) return null;
        const column = Math.floor((event.clientX - list.getBoundingClientRect().left) / cellWidth);
        return column >= 0 && column < term.cols ? { column, row } : null;
      },
      dispose() {
        disposed = true;
        views.delete(view);
        cancelAnimationFrame(frame);
        clearTimeout(autoCopyTimer);
        window.removeEventListener("pointerup", release);
        window.removeEventListener("pointercancel", release);
        window.removeEventListener("blur", release);
        for (const item of subscriptions) item.dispose();
        marker?.dispose();
        toolbar.remove();
        root.remove();
      },
    };
    views.add(view);
    schedule();
    return view;
  }

  document.addEventListener("selectionchange", () => {
    for (const view of views) view.selectionChanged();
  });

  window.WebTermText = { attach, _test: { paletteColor, readable } };
})();
