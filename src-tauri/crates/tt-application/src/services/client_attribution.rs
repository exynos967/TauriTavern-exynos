const REFERER: &str = "https://github.com/exynos967/LumenTavern";
pub(crate) const TITLE: &str = "LumenTavern";

pub(crate) fn headers() -> [(&'static str, &'static str); 2] {
    [("HTTP-Referer", REFERER), ("X-Title", TITLE)]
}
