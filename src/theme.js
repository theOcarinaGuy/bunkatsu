// Runs in <head> before first paint so the page never flashes the wrong theme.
document.documentElement.classList.add("js");
try { document.documentElement.setAttribute("data-theme", localStorage.getItem("bunkatsu.theme") || "auto"); } catch (e) {}
