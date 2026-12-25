// Before the first paint, so a dark page never flashes white. The same key as @visaldb/design.
// A file of its own, as the Content-Security-Policy of the server blocks scripts in the page.
{
  const theme =
    localStorage.getItem("theme") ??
    (matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light");
  document.documentElement.classList.toggle("dark", theme === "dark");
}
