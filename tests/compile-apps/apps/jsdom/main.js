const jsdom = require("jsdom");
const { JSDOM } = jsdom;

const dom = new JSDOM(`<!DOCTYPE html><p class="lead">Hello world</p><ul><li>one<li>two</ul>`, {
  url: "https://example.org/",
  runScripts: "outside-only",
});
const { document } = dom.window;

console.log(document.querySelector("p").textContent);
console.log([...document.querySelectorAll("li")].map((li) => li.outerHTML).join(""));
document.querySelector("p").style.color = "red";
console.log(dom.window.getComputedStyle(document.querySelector("p")).display, document.querySelector("p").getAttribute("style"));
console.log(dom.window.eval("document.title = 'set'; location.href + ' ' + document.title"));
console.log(dom.serialize());
