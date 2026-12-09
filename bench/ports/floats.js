let x = 0.0, y = 1.5; for (let i = 0; i < 5000000; i++) { x = x + y * 0.5; if (x > 1000.0) x = x - 1000.0; } console.log(x);
