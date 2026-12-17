-- SPDX-License-Identifier: AGPL-3.0-only
-- Example client write: serve app.example.com from two upstreams on the private network.
INSERT INTO engine.routes (host, upstreams)
VALUES ('app.example.com', ARRAY['10.0.0.2:3000', '10.0.0.3:3000']);
