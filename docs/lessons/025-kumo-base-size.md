# Kumo's base size is only a token

Found in December 2026 while polishing the admin pages. They used Kumo then; since later that
month they use `@visaldb/design`, whose theme sets the size on `body` itself. The rule still holds.

## What went wrong

Most text of the admin pages was 16px, while Kumo is made for 14px. Its components looked right
and everything around them did not.

## Why

Kumo's theme sets `--text-base` to 14px, so `text-base` is 14px. But that is only a token: nothing
puts it on the page. Text with no size class of its own inherits from `body`, and Tailwind's
preflight leaves that at the browser's 16px. The import order that Kumo's README asks for was
right, which made it look as if the theme was not loaded.

## The rule

**A design system's tokens size what uses them, not the page.** Set the base size on `body`
yourself if its theme does not, and check text that has no class, not only the components.

## Guarded by

Nothing automatic: look at text without a size class in the browser.
