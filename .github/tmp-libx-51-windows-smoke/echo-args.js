'use strict';
const fs = require('fs');
fs.writeFileSync(process.env.SMOKE_OUT, JSON.stringify(process.argv.slice(2)));
