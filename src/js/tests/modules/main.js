import greet, { name as who } from "greeter";
import { double, counter, bump } from "./lib/math.js";
import * as chain from "./lib/a.js";
import { readLater } from "./lib/cycle.js";

export const fromMain = "exported by main";
order.push("main.js");
eq("bare name through the import map, default + named", greet(who), "hello world");
eq("a chain of imports", [double(4), chain.value], [8, "a>b>c2"]);
eq("import.meta.url", import.meta.url.endsWith("/main.js"), true);
bump();
eq("live binding", counter, 1);
eq("a cycle back to this module", readLater(), "exported by main");
eq("namespace object", [Object.keys(chain), typeof chain[Symbol.toStringTag]], [["value"], "string"]);

await new Promise((resolve) => setTimeout(resolve, 20));
order.push("main.js after await");
