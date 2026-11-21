// M3 acceptance: create/inspect/mutate a DOM, attributes, classes,
// innerHTML subset, querySelectorAll, and click/input/keydown events.
const app = document.createElement("div");
app.id = "app";
app.className = "panel";
app.setAttribute("data-ready", "yes");

const h = document.createElement("h1");
h.textContent = "Native DOM";
const btn = document.createElement("button");
btn.id = "go";
btn.className = "btn primary";
btn.textContent = "Click me";
app.appendChild(h);
app.appendChild(btn);
document.body.appendChild(app);

let clicks = 0;
let bubbled = 0;
document.addEventListener("click", () => bubbled++);
btn.addEventListener("click", (ev) => {
  clicks++;
  h.textContent = `Clicked ${clicks}`;
  h.setAttribute("data-count", String(clicks));
  app.classList.add("active");
  if (ev && ev.target && ev.target.id === "go") app.setAttribute("data-target", "ok");
});

btn.click();
btn.dispatchEvent(new MouseEvent("click", { bubbles: true }));

const prevented = btn.dispatchEvent(
  new CustomEvent("custom", { bubbles: true, cancelable: true, detail: 7 })
);

const input = document.createElement("input");
input.id = "name";
input.setAttribute("value", "ferrum");
app.appendChild(input);
let inputEvents = 0;
input.addEventListener("input", () => inputEvents++);
input.addEventListener("keydown", (ev) => {
  if (ev.key === "Enter") inputEvents += 10;
});
input.value = "ferrumos";
input.dispatchEvent(new Event("input", { bubbles: true }));
input.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));

const list = document.createElement("ul");
list.innerHTML = '<li class="item" data-n="1">one</li><li class="item" data-n="2">two</li>';
app.appendChild(list);
const items = document.querySelectorAll("#app li.item");

const canvas = document.createElement("canvas");
canvas.width = 64;
canvas.height = 32;
const ctx = canvas.getContext("2d");
ctx.fillStyle = "#0f0";
ctx.fillRect(0, 0, 10, 10);
ctx.fillText("hi", 1, 2);

document.title = "DOM Test";

const checks = {
  create: document.getElementById("go") === btn,
  text: h.textContent === "Clicked 2",
  attr: h.getAttribute("data-count") === "2" && app.getAttribute("data-ready") === "yes",
  class: app.classList.contains("active") && btn.className === "btn primary",
  query: items.length === 2 && items[1].getAttribute("data-n") === "2",
  inner_html: items[0].outerHTML.indexOf("one") >= 0,
  events: clicks === 2 && bubbled === 2 && inputEvents === 11,
  cancel: prevented === true,
  canvas: ctx.ops.length === 2,
  title: document.title === "DOM Test",
  serialize: app.outerHTML.indexOf('id="app"') >= 0,
};

for (const [name, ok] of Object.entries(checks)) {
  print(`${ok ? "PASS" : "FAIL"} dom_${name}`);
}

window.addEventListener("load", () => print("PASS dom_load"));

if (Object.values(checks).every(Boolean)) print("DOM PASS");
else {
  print("DOM FAIL");
  throw new Error("DOM checks failed");
}
print(`DOM ${app.innerHTML}`);
