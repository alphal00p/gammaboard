import { expect, test } from "vitest";
import { observableLabel } from "./observableLabels";

test("observable labels distinguish shared titles and avoid duplicating identical or missing labels", () => {
  expect(observableLabel("jet_pt_002", "jet_pt")).toBe("jet_pt (jet_pt_002)");
  expect(observableLabel("jet_pt_050", "jet_pt")).toBe("jet_pt (jet_pt_050)");
  expect(observableLabel("jet_pt", "jet_pt")).toBe("jet_pt");
  expect(observableLabel(null, "H E")).toBe("H E");
  expect(observableLabel("higgs_energy", "")).toBe("higgs_energy");
});
