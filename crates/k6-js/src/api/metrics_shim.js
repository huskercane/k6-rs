// The constructors of k6/metrics: Trend, Counter, Rate and Gauge.
(function () {
    // The number k6 records for `value`, or NaN if it rejects it.
    function toNumber(value) {
        if (value === null) return NaN;
        var number = Number(value);
        // Also what k6 does: '0' and [] are truthy, so they count as 1.
        return number === 0 && value ? 1 : number;
    }

    // Keys and values alternate.
    function flatten(metric, tags) {
        var flat = [];
        if (tags === undefined || tags === null) return flat;
        var keys = Object.keys(tags);
        for (var i = 0; i < keys.length; i++) {
            var value = tags[keys[i]];
            var type = typeof value;
            if (type !== 'string' && type !== 'number' && type !== 'boolean') {
                throw new Error("cannot add tags for the '" + metric +
                    "' custom metric: invalid value for metric tag '" + keys[i] +
                    "': only String, Boolean and Number types are accepted as a metric tag values");
            }
            flat.push(keys[i], String(value));
        }
        return flat;
    }

    function warn(message) {
        if (typeof console !== 'undefined') {
            console.warn(message + ', a number or a boolean value is expected');
        }
    }

    // Returns whether the value was recorded, as k6 does.
    function adder(record) {
        return function add(value, tags) {
            if (arguments.length === 0) {
                warn("no value was provided for metric '" + this.name + "'");
                return false;
            }
            var number = toNumber(value);
            if (number !== number) {
                warn("'" + value + "' is an invalid value for metric '" + this.name + "'");
                return false;
            }
            record(this.name, number, flatten(this.name, tags));
            return true;
        };
    }

    globalThis.Trend = function Trend(name, isTime) {
        this.name = name;
        this.isTime = !!isTime;
        __metrics_register(name, 'trend', this.isTime);
    };
    Trend.prototype.add = adder(__metrics_trend_add);

    globalThis.Counter = function Counter(name) {
        this.name = name;
        __metrics_register(name, 'counter', false);
    };
    Counter.prototype.add = adder(__metrics_counter_add);

    globalThis.Rate = function Rate(name) {
        this.name = name;
        __metrics_register(name, 'rate', false);
    };
    Rate.prototype.add = adder(__metrics_rate_add);

    globalThis.Gauge = function Gauge(name) {
        this.name = name;
        __metrics_register(name, 'gauge', false);
    };
    Gauge.prototype.add = adder(__metrics_gauge_set);
})();
