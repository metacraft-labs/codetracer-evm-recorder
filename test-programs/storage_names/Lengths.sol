// SPDX-License-Identifier: MIT
pragma solidity ^0.8.0;

contract Lengths {
    struct Book {
        uint256 id;
        uint256[] pages;
        mapping(uint256 => uint256) notes;
    }

    string public title;
    Book internal book;
    uint256 public done;

    function run() public {
        title = "short";
        title = "a title that is certainly longer than thirty-two bytes";
        book.pages.push(7);
        book.notes[2] = 4;
        book.id = 5;
        done = 1;
    }
}
