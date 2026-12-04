var config = {min_dp: 10, names: ['a', 'b']};
var counter = 0;
function a1(s) { return helper(s) && s.DP >= config.min_dp; }
function helper(s) { return s.het; }
function hoist() { if (false) { var x = 1; } return x === undefined; }
function hoist2() { y = 5; var y; return y == 5; }
function hoist3() { return typeof inner == 'function'; function inner() {} }
function count() { counter += 1; return counter; }
function shadow(config) { return config === 7; }
function noret() { 1 + 1; }
function early(s) { if (s.het) return true; return false; }
function nested() { function g(n) { return n * 2; } return g(4) == 8; }
function rec(n) { return n <= 0 ? 0 : 1 + rec(n - 1); }
function closure_counter() { var c = 0; return function() { c++; return c; }; }
var cc = closure_counter();
function defglobal() { leaked = 3; return true; }
function useleak() { return leaked == 3; }
var fexpr = function(s) { return s.hom_ref; };
