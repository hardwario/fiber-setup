import { describe, expect, it } from "vitest";
import { groups } from "./groups";

describe("groups", () => {
  it("keeps one group when all are alike", () => {
    expect(groups(["a", "b", "c"], () => "same")).toEqual([["a", "b", "c"]]);
  });

  it("puts each group where its key first comes, its items in their order", () => {
    const fibers = [
      { name: "fiber-1", user: "pi" },
      { name: "fiber-2", user: "admin" },
      { name: "fiber-3", user: "pi" },
    ];
    expect(groups(fibers, (f) => f.user).map((g) => g.map((f) => f.name))).toEqual([
      ["fiber-1", "fiber-3"],
      ["fiber-2"],
    ]);
  });

  it("has no group for no items", () => {
    expect(groups([], () => "")).toEqual([]);
  });
});
