import "@testing-library/jest-dom";
import { afterEach } from "vitest";
import { clearResourceCache } from "./services/resourceCache";
afterEach(clearResourceCache);

// jsdom has no layout/media queries; these APIs are used by MUI and CodeMirror.
if (!window.matchMedia) {
  window.matchMedia = (media) => ({ matches: false, media, addListener() {}, removeListener() {},
    addEventListener() {}, removeEventListener() {} });
}
if (!Range.prototype.getClientRects) {
  Range.prototype.getClientRects = () => [];
  Range.prototype.getBoundingClientRect = () => new DOMRect();
}
