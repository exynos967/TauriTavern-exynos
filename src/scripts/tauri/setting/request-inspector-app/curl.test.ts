import { expect, test } from '@rstest/core';

import { buildCurl } from './curl';

test('cURL names credentials as variables, survives quotes, and ends its heredoc after the body', () => {
    const body = '{\n  "note": "it\'s",\nTT_REQUEST_BODY\n}';
    const curl = buildCurl({
        transport: 'http',
        method: 'POST',
        url: 'https://api.example.com/v1/models/x:generate?key=[redacted]&alt=sse',
        headers: [
            { name: 'authorization', value: '[redacted]' },
            { name: 'x-title', value: 'Bob\'s "app"' },
        ],
    }, body);

    expect(curl).toBe([
        'curl -X POST "https://api.example.com/v1/models/x:generate?key=$QUERY_KEY&alt=sse" \\',
        '  -H "authorization: $HEADER_AUTHORIZATION" \\',
        '  -H \'x-title: Bob\'\\\'\'s "app"\' \\',
        '  --data-binary @- <<\'TT_REQUEST_BODY_1\'',
        body,
        'TT_REQUEST_BODY_1',
        '',
    ].join('\n'));
    expect(buildCurl({ transport: 'websocket', method: 'GET', url: 'wss://api.example.com/v1/responses', headers: [] }, body)).toBeNull();
});
