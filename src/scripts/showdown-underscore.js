/** @type {RegExp | null | undefined} */
let cachedUnderscoreRegex;

function getUnderscoreRegex() {
    if (cachedUnderscoreRegex !== undefined) {
        return cachedUnderscoreRegex;
    }
    try {
        cachedUnderscoreRegex = new RegExp('(<code(?:\\s+[^>]*)?>[\\s\\S]*?<\\/code>|<style(?:\\s+[^>]*)?>[\\s\\S]*?<\\/style>)|\\b(?<!_)_(?!_)(.*?)(?<!_)_(?!_)\\b', 'gi');
    } catch {
        console.log('Showdown-underscore extension: Negative lookbehind not supported. Skipping.');
        cachedUnderscoreRegex = null;
    }
    return cachedUnderscoreRegex;
}

// Showdown extension that replaces words surrounded by singular underscores with <em> tags
export const markdownUnderscoreExt = () => {
    const regex = getUnderscoreRegex();
    if (!regex) {
        return [];
    }

    return [{
        type: 'output',
        filter: (text) => {
            if (!text || !text.includes('_')) {
                return text;
            }
            regex.lastIndex = 0;
            return text.replace(regex, (match, tagContent, italicContent) => {
                if (tagContent) {
                    // If it's inside <code> or <style> tags, return unchanged
                    return match;
                }
                if (italicContent) {
                    // If it's an italic group, apply the replacement
                    return '<em>' + italicContent + '</em>';
                }
                // If none of the conditions are met, return the original match
                return match;
            });
        },
    }];
};
