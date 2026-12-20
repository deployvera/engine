const body = require("fs").readFileSync("dist/index.html");
require("http").createServer((_, res) => res.end(body)).listen(process.env.PORT || 8080, "0.0.0.0");
