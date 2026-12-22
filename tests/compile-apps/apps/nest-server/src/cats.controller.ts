import { Body, Controller, Get, Param, ParseIntPipe, Post } from "@nestjs/common";
import { CatsService } from "./cats.service.js";
import { CreateCatDto } from "./create-cat.dto.js";

@Controller("cats")
export class CatsController {
  constructor(private readonly catsService: CatsService) {}

  @Post()
  create(@Body() dto: CreateCatDto) {
    return { dto: dto.constructor.name, cat: this.catsService.create(dto) };
  }

  @Get(":id")
  findOne(@Param("id", ParseIntPipe) id: number) {
    return this.catsService.findOne(id);
  }
}
