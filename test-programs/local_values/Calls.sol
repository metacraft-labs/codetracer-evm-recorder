// SPDX-License-Identifier: MIT
pragma solidity ^0.8.19;

/// Variables set from calls of other functions, which leave their own values on the stack.
contract Calls {
    function run() public pure returns (uint256) {
        uint256 gross = 1000;
        uint256 net = afterFee(gross);
        uint256 paid = share(net);
        (uint256 low, uint256 high) = bounds(paid);
        uint256 rest = net - paid;
        return rest + low + high;
    }

    function afterFee(uint256 amount) internal pure returns (uint256) {
        uint256 fee = (amount * 400) / 10000;
        return amount - fee;
    }

    function share(uint256 total) internal pure returns (uint256 sum) {
        for (uint256 round = 1; round < 4; round++) {
            uint256 part = scale(total, round);
            sum = sum + part;
        }
    }

    function scale(uint256 value, uint256 by) internal pure returns (uint256) {
        uint256 scaled = value * by;
        return scaled / 10;
    }

    function bounds(uint256 middle) internal pure returns (uint256, uint256) {
        return (middle - 1, middle + 1);
    }
}
