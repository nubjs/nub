import { IsInt, IsString, Max, MinLength } from "class-validator";

export class CreateCatDto {
  @IsString()
  @MinLength(2)
  name: string;

  @IsInt()
  @Max(30)
  age: number;
}
